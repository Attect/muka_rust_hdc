//! USB device enumeration and async management for HDC host.
//!
//! Uses libusb1_sys directly for async bulk transfers with a dedicated event
//! thread, eliminating the Mutex bottleneck of the synchronous rusb approach.
//! Device enumeration still uses rusb for convenience.
//!
//! ## 生命周期安全（2026-11-27 根治重构）
//!
//! libusb 硬性约束：**句柄上存在未完成 transfer 时调用 `libusb_close` 是未定义行为**
//! （Windows 后端的内核 overlapped IO 完成回调会引用已释放结构，实测 0xC0000005 访问违例）。
//! 旧实现 drop 时先停事件线程再立即 close，断开场景（拔线/虚假重枚举/强杀重启）下
//! in-flight 的 bulk 读（超时可达 30s）恰无事件服务，close 即崩溃。
//!
//! 现行设计：
//! 1. **进程级常驻事件线程**（[`ensure_event_thread`]，OnceLock 单例，进程退出前永不停止），
//!    所有连接共享同一 GlobalContext 事件服务；
//! 2. **in-flight 计数**（[`INFLIGHT_TRANSFERS`]）：提交 +1、回调完成 -1；
//! 3. **延迟安全关闭**：连接 drop 不直接 close，而是把句柄放入 [`CLOSE_GRAVEYARD`]，
//!    由常驻事件线程每轮确认对应 in-flight 归零后才 `release_interface` + `libusb_close`。

use rusb::UsbContext;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::io::{self, Error, ErrorKind};
use std::os::raw::c_void;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{debug, info, warn, trace};

const HARMONY_CLASS: u8 = 0xFF;
const HARMONY_SUBCLASS: u8 = 0x50;
const HARMONY_PROTOCOL: u8 = 0x01;
const HARMONY_EP_NUM: u8 = 2;

/// 尚未完成（提交后、回调处理完前）的 libusb transfer 数量
static INFLIGHT_TRANSFERS: AtomicUsize = AtomicUsize::new(0);

/// 单个 in-flight transfer 的堆上下文：oneshot 回传通道 + transfer 专属缓冲。
/// 由 `Box::into_raw` 交给 libusb user_data，回调线程 `Box::from_raw` 统一释放；
/// 调用方协程取消时上下文不受影响（缓冲所有权随回调路径存活，无悬垂）。
struct TransferCtx {
    tx: tokio::sync::oneshot::Sender<(io::Result<usize>, Box<[u8]>)>,
    buf: Box<[u8]>,
}

/// 等待安全关闭的连接（in-flight 归零后由常驻事件线程执行 release+close）
struct PendingClose {
    handle: *mut libusb1_sys::libusb_device_handle,
    interface: i32,
}
// 句柄指针仅由常驻 libusb 事件线程串行消费（release/close），跨线程入队是有意为之
unsafe impl Send for PendingClose {}

/// 墓园队列：drop 后等待 in-flight 归零的句柄
static CLOSE_GRAVEYARD: OnceLock<Mutex<Vec<PendingClose>>> = OnceLock::new();

/// 事件线程单例句柄（OnceLock 的初始化即保证线程只启动一次）
static EVENT_THREAD: OnceLock<()> = OnceLock::new();

fn graveyard() -> &'static Mutex<Vec<PendingClose>> {
    CLOSE_GRAVEYARD.get_or_init(|| Mutex::new(Vec::new()))
}

/// 启动进程级常驻 libusb 事件线程（幂等）。
///
/// 该线程是唯一的事件服务者：处理所有已提交 transfer 的完成回调，
/// 并每轮检查墓园队列，把 in-flight 已归零的句柄安全关闭。
fn ensure_event_thread() {
    EVENT_THREAD.get_or_init(|| {
        std::thread::Builder::new()
            .name("libusb-events".into())
            .spawn(|| {
                info!("libusb event thread started (process-lifetime)");
                let ctx = unsafe { rusb::GlobalContext::default().as_raw() };
                loop {
                    unsafe {
                        let mut tv = libc::timeval { tv_sec: 0, tv_usec: 100_000 };
                        libusb1_sys::libusb_handle_events_timeout_completed(ctx, &mut tv, std::ptr::null_mut());
                    }
                    // 事件处理完一轮后，扫描墓园：in-flight 已归零的句柄才允许释放
                    let mut graveyard = match graveyard().lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if graveyard.is_empty() {
                        continue;
                    }
                    let inflight = INFLIGHT_TRANSFERS.load(Ordering::SeqCst);
                    if inflight == 0 {
                        for pending in graveyard.drain(..) {
                            unsafe {
                                let _ = libusb1_sys::libusb_release_interface(pending.handle, pending.interface);
                                libusb1_sys::libusb_close(pending.handle);
                            }
                            debug!("libusb handle closed safely (inflight drained)");
                        }
                    }
                }
            })
            .expect("failed to spawn libusb event thread");
    });
}

#[derive(Debug, Clone)]
pub struct UsbDeviceInfo {
    pub serial_number: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub device_address: u8,
}

/// Async USB connection using libusb async API served by the process-lifetime
/// event thread. Multiple read/write transfers can be in flight concurrently
/// without locking.
///
/// drop 时句柄进入墓园队列延迟安全关闭（见模块文档），本结构自身不做任何 libusb 释放。
pub struct AsyncUsbConnection {
    pub handle: *mut libusb1_sys::libusb_device_handle,
    pub interface: u8,
    pub bulk_in: u8,
    pub bulk_out: u8,
    pub max_packet_size: u16,
}

// libusb device handles are safe to send across threads; 关闭由常驻事件线程串行执行。
unsafe impl Send for AsyncUsbConnection {}
unsafe impl Sync for AsyncUsbConnection {}

impl Drop for AsyncUsbConnection {
    fn drop(&mut self) {
        // 不直接 release/close：若仍有 in-flight transfer（如拔线时挂起的 30s 超时读），
        // close 句柄是未定义行为。交由常驻事件线程在 in-flight 归零后安全关闭。
        ensure_event_thread();
        let pending = PendingClose {
            handle: self.handle,
            interface: self.interface as i32,
        };
        match graveyard().lock() {
            Ok(mut g) => g.push(pending),
            Err(poisoned) => poisoned.into_inner().push(pending),
        }
        trace!("connection dropped, handle queued for safe close");
    }
}

impl AsyncUsbConnection {
    /// Submit an async bulk transfer with an owned heap buffer and await completion.
    ///
    /// 缓冲所有权随 transfer 存活（通过 TransferCtx 由回调统一释放/归还）：
    /// 调用方协程取消（future drop）不会使 libusb 引用的缓冲悬垂，
    /// 事件线程的回调访问的始终是堆上存活的内存。返回 `(io::Result<usize>, buf)`，
    /// 读传输的数据经 buf 归还调用方。
    async fn submit_transfer(
        &self,
        endpoint: u8,
        mut buf: Box<[u8]>,
        timeout_ms: u32,
    ) -> io::Result<(io::Result<usize>, Box<[u8]>)> {
        let (tx, rx) = tokio::sync::oneshot::channel::<(io::Result<usize>, Box<[u8]>)>();
        // 预先捕获堆缓冲的原始指针与长度：buf move 进 ctx 后堆地址不变，
        // fill_bulk_transfer 直接使用原始指针，避免对 ctx raw pointer 的隐式 autoref。
        let buf_ptr = buf.as_mut_ptr();
        let buf_len = buf.len();
        let ctx = Box::new(TransferCtx { tx, buf });
        let ctx_ptr = Box::into_raw(ctx);

        let transfer = unsafe { libusb1_sys::libusb_alloc_transfer(0) };
        if transfer.is_null() {
            drop(unsafe { Box::from_raw(ctx_ptr) });
            return Err(Error::new(ErrorKind::Other, "libusb_alloc_transfer failed"));
        }

        // 常驻事件线程安全关闭依赖 in-flight 计数：提交 +1，回调处理完 -1
        INFLIGHT_TRANSFERS.fetch_add(1, Ordering::SeqCst);

        unsafe {
            libusb1_sys::libusb_fill_bulk_transfer(
                transfer,
                self.handle,
                endpoint,
                buf_ptr,
                buf_len as i32,
                Self::transfer_callback,
                ctx_ptr as *mut c_void,
                timeout_ms,
            );

            let r = libusb1_sys::libusb_submit_transfer(transfer);
            if r != 0 {
                // 提交失败：transfer 不会进入事件循环，由本线程回收上下文并回滚计数
                drop(Box::from_raw(ctx_ptr));
                INFLIGHT_TRANSFERS.fetch_sub(1, Ordering::SeqCst);
                libusb1_sys::libusb_free_transfer(transfer);
                return Err(Error::new(
                    ErrorKind::Other,
                    format!("libusb_submit_transfer failed: {r}"),
                ));
            }
        }

        // 调用方取消时 ctx 与缓冲仍由回调线程安全释放，取消路径无悬垂
        let (result, buf) = rx
            .await
            .map_err(|_| Error::new(ErrorKind::Other, "USB transfer cancelled (sender dropped)"))?;
        Ok((result, buf))
    }

    extern "system" fn transfer_callback(transfer: *mut libusb1_sys::libusb_transfer) {
        unsafe {
            let mut ctx = Box::from_raw(
                (*transfer).user_data as *mut TransferCtx,
            );
            let status = (*transfer).status;
            let actual_length = (*transfer).actual_length as usize;

            let result = match status {
                0 => Ok(actual_length),
                2 => Err(Error::new(ErrorKind::TimedOut, "USB transfer timed out")),
                3 => Err(Error::new(ErrorKind::Interrupted, "USB transfer cancelled")),
                4 => Err(Error::new(ErrorKind::Other, "USB transfer stalled")),
                5 => Err(Error::new(ErrorKind::NotConnected, "USB device disconnected")),
                6 => Err(Error::new(ErrorKind::Other, "USB transfer overflow")),
                _ => Err(Error::new(
                    ErrorKind::Other,
                    format!("USB transfer failed: status={status}"),
                )),
            };

            libusb1_sys::libusb_free_transfer(transfer);
            // free 后才递减计数：保证墓园关闭动作只在本 transfer 彻底释放后发生
            INFLIGHT_TRANSFERS.fetch_sub(1, Ordering::SeqCst);
            // 缓冲所有权随消息归还调用方（接收端不存在时 ctx 与缓冲在此线程安全释放）
            let _ = ctx.tx.send((result, std::mem::take(&mut ctx.buf)));
        }
    }

    /// Read up to `len` bytes from a bulk IN endpoint.
    /// 返回 `(实际字节数, 缓冲)`，缓冲所有权归调用方。
    pub async fn read_bulk(
        &self,
        endpoint: u8,
        len: usize,
        timeout_ms: u32,
    ) -> io::Result<(usize, Box<[u8]>)> {
        let buf = vec![0u8; len].into_boxed_slice();
        let (result, buf) = self.submit_transfer(endpoint, buf, timeout_ms).await?;
        result.map(|n| (n, buf))
    }

    /// Write all bytes in `data` to a bulk OUT endpoint.
    pub async fn write_bulk(&self, endpoint: u8, data: &[u8], timeout_ms: u32) -> io::Result<usize> {
        // 数据拷入堆缓冲随 transfer 存活，调用方取消无悬垂。
        let buf = data.to_vec().into_boxed_slice();
        let (result, _) = self.submit_transfer(endpoint, buf, timeout_ms).await?;
        result
    }
}

/// Enumerate connected HarmonyOS devices via USB.
pub async fn enumerate_harmony_devices() -> Vec<UsbDeviceInfo> {
    debug!("usb: starting device enumeration");
    let result = tokio::task::spawn_blocking(|| {
        let mut devices = Vec::new();
        let dev_list = match rusb::devices() {
            Ok(list) => list,
            Err(e) => {
                warn!("usb: Failed to list USB devices: {e}");
                return devices;
            }
        };
        for device in dev_list.iter() {
            let desc = match device.device_descriptor() {
                Ok(d) => d,
                Err(_) => continue,
            };
            debug!("USB device: VID={:04X} PID={:04X}", desc.vendor_id(), desc.product_id());

            // Try to read serial number. If device is already open (e.g., by an
            // active session), open() may fail on Windows. Skip it - it is already
            // being managed by an existing session.
            let serial = match device.open() {
                Ok(handle) => {
                    match handle.read_serial_number_string_ascii(&desc) {
                        Ok(s) => s,
                        Err(_) => {
                            debug!("usb: failed to read serial for VID={:04X} PID={:04X}",
                                   desc.vendor_id(), desc.product_id());
                            continue;
                        }
                    }
                }
                Err(_) => {
                    debug!("usb: device already open or busy VID={:04X} PID={:04X}, skipping",
                           desc.vendor_id(), desc.product_id());
                    continue;
                }
            };

            // Check configurations for HDC interface
            let mut found = false;
            match device.active_config_descriptor().or_else(|_| device.config_descriptor(0)) {
                Ok(config) => {
                    for interface in config.interfaces() {
                        for alt in interface.descriptors() {
                            if alt.class_code() == HARMONY_CLASS
                                && alt.sub_class_code() == HARMONY_SUBCLASS
                                && alt.protocol_code() == HARMONY_PROTOCOL
                                && alt.endpoint_descriptors().count() == HARMONY_EP_NUM as usize
                            {
                                debug!(
                                    "Found HarmonyOS device: serial={}, VID={:04X}, PID={:04X}",
                                    serial, desc.vendor_id(), desc.product_id()
                                );
                                devices.push(UsbDeviceInfo {
                                    serial_number: serial.clone(),
                                    vendor_id: desc.vendor_id(),
                                    product_id: desc.product_id(),
                                    device_address: device.address(),
                                });
                                found = true;
                                break;
                            }
                        }
                        if found { break; }
                    }
                }
                Err(_) => {}
            }
        }
        devices
    }).await.unwrap_or_default();

    debug!("usb: enumeration complete, found {} devices", result.len());
    result
}

/// Open and claim a HarmonyOS USB device by serial number,
/// returning an async connection with a dedicated libusb event thread.
pub async fn connect_usb_device(serial: &str) -> io::Result<AsyncUsbConnection> {
    let serial = serial.to_string();
    let result = tokio::task::spawn_blocking(move || {
        let dev_list = rusb::devices()
            .map_err(|e| Error::new(ErrorKind::Other, format!("list devices failed: {e}")))?;

        for device in dev_list.iter() {
            let desc = device.device_descriptor()
                .map_err(|e| Error::new(ErrorKind::Other, format!("device descriptor failed: {e}")))?;

            let mut handle = match device.open() {
                Ok(h) => h,
                Err(_) => continue,
            };

            let dev_serial = match handle.read_serial_number_string_ascii(&desc) {
                Ok(s) => s,
                Err(_) => continue,
            };

            if dev_serial != serial {
                continue;
            }

            // Find HDC interface using active config descriptor (matches official behavior)
            let config = device.active_config_descriptor()
                .or_else(|_| device.config_descriptor(0))
                .map_err(|e| Error::new(ErrorKind::Other, format!("config descriptor failed: {e}")))?;

            let mut target_interface = None;
            let mut target_bulk_in = None;
            let mut target_bulk_out = None;

            for interface in config.interfaces() {
                for alt in interface.descriptors() {
                    if alt.class_code() == HARMONY_CLASS
                        && alt.sub_class_code() == HARMONY_SUBCLASS
                        && alt.protocol_code() == HARMONY_PROTOCOL
                    {
                        let mut bulk_in_addr = None;
                        let mut bulk_out_addr = None;

                        for ep in alt.endpoint_descriptors() {
                            if ep.transfer_type() == rusb::TransferType::Bulk {
                                if ep.direction() == rusb::Direction::In {
                                    bulk_in_addr = Some(ep.address());
                                } else {
                                    bulk_out_addr = Some(ep.address());
                                }
                            }
                        }

                        if let (Some(in_addr), Some(out_addr)) = (bulk_in_addr, bulk_out_addr) {
                            target_interface = Some(interface.number());
                            target_bulk_in = Some(in_addr);
                            target_bulk_out = Some(out_addr);
                            break;
                        }
                    }
                }
                if target_interface.is_some() { break; }
            }

            if let (Some(iface_num), Some(in_addr), Some(out_addr)) = (target_interface, target_bulk_in, target_bulk_out) {
                debug!("Claiming interface {iface_num} for device {serial}, Bulk IN={in_addr}, Bulk OUT={out_addr}");
                handle.claim_interface(iface_num)
                    .map_err(|e| Error::new(ErrorKind::Other, format!("claim interface failed: {e}")))?;

                let max_packet_size = config.interfaces()
                    .flat_map(|i| i.descriptors())
                    .flat_map(|a| a.endpoint_descriptors())
                    .find(|e| e.address() == out_addr)
                    .map(|e| e.max_packet_size())
                    .unwrap_or(512);

                // Get raw pointer for async transfers, then prevent rusb from
                // auto-releasing interfaces or closing the handle.
                let raw_handle = handle.as_raw();
                std::mem::forget(handle);

                // 进程级常驻事件线程：负责所有 transfer 的完成回调与墓园句柄的安全关闭
                ensure_event_thread();

                return Ok(AsyncUsbConnection {
                    handle: raw_handle,
                    interface: iface_num,
                    bulk_in: in_addr,
                    bulk_out: out_addr,
                    max_packet_size,
                });
            }

            return Err(Error::new(ErrorKind::NotFound, "No matching interface found on device"));
        }

        Err(Error::new(ErrorKind::NotFound, "USB device not found"))
    }).await.map_err(|e| Error::new(ErrorKind::Other, format!("spawn blocking failed: {e}")))?;

    result
}

/// Spawn a libusb hotplug watcher that notifies over a channel whenever any
/// USB device is connected or disconnected.
///
/// Returns `Some(receiver)` if the platform supports libusb hotplug,
/// or `None` if hotplug is unavailable (caller should fall back to polling).
pub fn spawn_hotplug_watcher() -> Option<mpsc::Receiver<()>> {
    if !rusb::has_hotplug() {
        info!("libusb hotplug not supported on this platform");
        return None;
    }

    let (tx, rx) = mpsc::channel(16);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_clone = stop_flag.clone();

    struct Handler {
        tx: mpsc::Sender<()>,
    }

    impl<T: rusb::UsbContext> rusb::Hotplug<T> for Handler {
        fn device_arrived(&mut self, _device: rusb::Device<T>) {
            trace!("libusb hotplug: device arrived");
            let _ = self.tx.try_send(());
        }
        fn device_left(&mut self, _device: rusb::Device<T>) {
            trace!("libusb hotplug: device left");
            let _ = self.tx.try_send(());
        }
    }

    std::thread::spawn(move || {
        let context = match rusb::Context::new() {
            Ok(ctx) => ctx,
            Err(e) => {
                warn!("Failed to create rusb context for hotplug: {e}");
                return;
            }
        };

        let handler = Handler { tx };
        let _reg: rusb::Registration<rusb::Context> = match rusb::HotplugBuilder::new()
            .enumerate(true)
            .register(&context, Box::new(handler))
        {
            Ok(r) => r,
            Err(e) => {
                warn!("Failed to register hotplug callback: {e}");
                return;
            }
        };

        info!("libusb hotplug watcher started");

        while !stop_clone.load(Ordering::Relaxed) {
            match context.handle_events(Some(Duration::from_millis(500))) {
                Ok(_) => {}
                Err(rusb::Error::Interrupted) => {}
                Err(e) => {
                    warn!("Hotplug event handling error: {e}");
                }
            }
        }

        info!("libusb hotplug watcher stopped");
        // `_reg` is dropped here, which deregisters the callback.
    });

    Some(rx)
}
