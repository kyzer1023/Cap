use std::{
    ffi::{CStr, CString, c_char},
    path::Path,
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use ffmpeg::{
    codec::{self, decoder::Video as CodecVideo},
    frame::{self, Video},
    sys::{
        AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX, AVBufferRef, AVCodecContext, AVCodecHWConfig,
        AVHWDeviceType, AVHWFramesContext, AVPixelFormat, av_buffer_ref, av_buffer_unref,
        av_dict_free, av_dict_set, av_hwdevice_ctx_create, av_hwframe_transfer_data,
        avcodec_default_get_format, avcodec_get_hw_config,
    },
};
use tracing::{info, warn};

/// `AV_PIX_FMT_FLAG_HWACCEL`. A frame with this flag is a device surface.
const HWACCEL_FLAG: u64 = 1 << 3;

const PREFERRED_VAAPI_DRIVERS: &[&str] = &["i915", "xe", "amdgpu", "radeon"];

struct HwCallbackState {
    hw_format: AVPixelFormat,
    software_fallback: AtomicBool,
    /// Set only after `get_format` returns a pixel format. `software_fallback`
    /// stays false both before that call and after a hardware choice.
    format_chosen: AtomicBool,
}

/// Named path from the caller or `CAP_VAAPI_DEVICE`. `None` means scan render
/// nodes and pick one by kernel driver.
pub fn resolve_vaapi_node(explicit: Option<&str>, from_env: Option<&str>) -> Option<String> {
    let named = [explicit, from_env]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|path| !path.is_empty());
    named.map(str::to_string).or_else(select_vaapi_render_node)
}

fn kernel_driver(node: &Path) -> Option<String> {
    let name = node.file_name()?;
    let link =
        std::fs::read_link(Path::new("/sys/class/drm").join(name).join("device/driver")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

/// Lower ranks are tried first. NVIDIA has no VAAPI driver. vgem and vkms are
/// virtual. `None` skips a node whose driver cannot be read, so a hybrid
/// machine does not open `renderD128` just because it sorts first.
fn vaapi_driver_rank(driver: &str) -> Option<u8> {
    if driver.starts_with("nvidia") || matches!(driver, "vgem" | "vkms") {
        return None;
    }
    Some(
        PREFERRED_VAAPI_DRIVERS
            .iter()
            .position(|candidate| *candidate == driver)
            .and_then(|index| u8::try_from(index).ok())
            .unwrap_or(4),
    )
}

fn select_vaapi_node(mut nodes: Vec<(String, Option<String>)>) -> Option<String> {
    nodes.sort_by(|left, right| left.0.cmp(&right.0));
    nodes
        .into_iter()
        .filter_map(|(path, driver)| {
            let rank = driver.as_deref().and_then(vaapi_driver_rank)?;
            Some((rank, path))
        })
        .min_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)))
        .map(|(_, path)| path)
}

fn select_vaapi_render_node() -> Option<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return None;
    };
    let nodes = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            if !name.starts_with("renderD") {
                return None;
            }
            let path = format!("/dev/dri/{name}");
            let driver = kernel_driver(Path::new(name));
            Some((path, driver))
        })
        .collect();
    select_vaapi_node(nodes)
}

/// FFmpeg's VAAPI backend can return `EINVAL` when `open` on the render node
/// fails, so the create code is not a permission check. Opening the node
/// ourselves reports the kernel error.
fn vaapi_node_failure(node: &str) -> &'static str {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(node)
    {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            "vaapi device permission denied"
        }
        _ => "failed to create hw device context",
    }
}

fn callback_state<'a>(ctx: *mut AVCodecContext) -> Option<&'a HwCallbackState> {
    unsafe {
        (*ctx)
            .opaque
            .cast::<HwCallbackState>()
            .cast_const()
            .as_ref()
    }
}

unsafe extern "C" fn get_format(
    ctx: *mut AVCodecContext,
    pix_fmts: *const AVPixelFormat,
) -> AVPixelFormat {
    unsafe {
        let expected = callback_state(ctx)
            .map(|state| state.hw_format)
            .unwrap_or(AVPixelFormat::AV_PIX_FMT_NONE);
        let mut fmt = pix_fmts;

        loop {
            if *fmt == AVPixelFormat::AV_PIX_FMT_NONE {
                break;
            }

            if *fmt == expected && expected != AVPixelFormat::AV_PIX_FMT_NONE {
                if let Some(state) = callback_state(ctx) {
                    state.software_fallback.store(false, Ordering::Relaxed);
                    state.format_chosen.store(true, Ordering::Relaxed);
                }
                return *fmt;
            }

            fmt = fmt.offset(1);
        }

        // When the hardware format's setup fails (a busy or reset media
        // engine), FFmpeg drops it from the list and asks again. Choosing
        // nothing here would fail every packet, so take FFmpeg's default
        // software format and keep decoding on the CPU.
        warn!(
            hw_pix_fmt = ?expected,
            "Hardware decoder setup failed, falling back to software decode"
        );
        if let Some(state) = callback_state(ctx) {
            state.software_fallback.store(true, Ordering::Relaxed);
            state.format_chosen.store(true, Ordering::Relaxed);
        }
        avcodec_default_get_format(ctx, pix_fmts)
    }
}

/// Points the codec context at [`get_format`]. [`HwDevice`] owns both the
/// context and this state, and detaches the callback before either is freed.
unsafe fn install_get_format(context: *mut AVCodecContext, state: &Arc<HwCallbackState>) {
    unsafe {
        (*context).get_format = Some(get_format);
        (*context).opaque = Arc::as_ptr(state).cast_mut().cast();
    }
}

unsafe fn detach_callback(context: *mut AVCodecContext) {
    unsafe {
        if !context.is_null() {
            (*context).get_format = None;
            (*context).opaque = null_mut();
        }
    }
}

/// Hardware decoder bound to the callback state installed in its codec context.
///
/// Safe code cannot take the decoder out. Swapping it would leave `get_format`
/// pointing at state this value frees on drop:
///
/// ```compile_fail
/// fn swap(device: &mut ffmpeg_hw_device::HwDevice) {
///     let _decoder = device.video_mut();
/// }
/// ```
pub struct HwDevice {
    pub device_type: AVHWDeviceType,
    decoder: Option<CodecVideo>,
    ctx: *mut AVBufferRef,
    state: Arc<HwCallbackState>,
    downloads: AtomicUsize,
}

// `ctx` is only unreferenced from Drop. Callback flags are atomic, and the
// decoder context moves with this value.
unsafe impl Send for HwDevice {}

fn linux_gpu_frames() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("CAP_LINUX_GPU_FRAMES").as_deref() == Ok("1"))
}

fn hw_format_pixel(format: AVPixelFormat) -> ffmpeg::format::Pixel {
    ffmpeg::format::Pixel::from(format)
}

fn pixel_luma_depth(format: ffmpeg::format::Pixel) -> Option<u8> {
    let descriptor = format.descriptor()?;
    let depth = unsafe { (*descriptor.as_ptr()).comp[0].depth };
    u8::try_from(depth).ok().filter(|depth| *depth > 0)
}

fn cpu_readable(format: ffmpeg::format::Pixel) -> bool {
    let Some(descriptor) = format.descriptor() else {
        return false;
    };
    unsafe { (*descriptor.as_ptr()).flags & HWACCEL_FLAG == 0 }
}

impl HwDevice {
    /// Whether FFmpeg took a software format because the hardware setup
    /// failed, so the decoder is running on the CPU despite this device.
    pub fn is_software_fallback(&self) -> bool {
        self.state.software_fallback.load(Ordering::Relaxed)
    }

    /// Whether `get_format` has returned a hardware or software pixel format.
    pub fn format_chosen(&self) -> bool {
        self.state.format_chosen.load(Ordering::Relaxed)
    }

    /// Successful VAAPI downloads. A run is hardware only when this equals
    /// the number of frames returned.
    pub fn downloads(&self) -> usize {
        self.downloads.load(Ordering::Relaxed)
    }

    pub fn video(&self) -> &CodecVideo {
        self.decoder
            .as_ref()
            .expect("hardware device owns its decoder")
    }

    fn decoder_mut(&mut self) -> &mut CodecVideo {
        self.decoder
            .as_mut()
            .expect("hardware device owns its decoder")
    }

    pub fn send_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
        self.decoder_mut().send_packet(packet)
    }

    pub fn receive_frame(&mut self, frame: &mut frame::Video) -> Result<(), ffmpeg::Error> {
        self.decoder_mut().receive_frame(frame)
    }

    pub fn send_eof(&mut self) -> Result<(), ffmpeg::Error> {
        self.decoder_mut().send_eof()
    }

    pub fn flush(&mut self) {
        self.decoder_mut().flush();
    }

    /// `Ok(Some)` is a software frame downloaded from the device.
    /// `Ok(None)` means `src` is already a CPU frame, or a CUDA surface left
    /// on the device because `CAP_LINUX_GPU_FRAMES=1`.
    /// `Err` means `src` must not be published as a frame.
    pub fn get_hwframe(&self, src: &Video) -> Result<Option<Video>, &'static str> {
        let expected = hw_format_pixel(self.state.hw_format);
        if src.format() == expected {
            if self.device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA && linux_gpu_frames() {
                return Ok(None);
            }
            if self.device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI {
                let downloaded = download_vaapi_frame(src)?;
                self.downloads.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(downloaded));
            }
            return match transfer_frame(src, None) {
                Some(frame) if cpu_readable(frame.format()) => Ok(Some(frame)),
                _ => Err("hardware frame transfer failed"),
            };
        }
        if !cpu_readable(src.format()) {
            return Err("hardware frame format mismatch");
        }
        if self.device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI
            && pixel_luma_depth(src.format()).is_some_and(|depth| depth > 8)
        {
            return Err("VAAPI 10-bit surface");
        }
        Ok(None)
    }
}

fn finish_downloaded_frame(dst: &mut Video, src: &Video) {
    dst.set_pts(src.pts());
    // The transfer copies pixels only. Keep the colour tags so consumers
    // convert hardware-decoded frames with the same matrix as software ones.
    unsafe {
        let (dst, src) = (&mut *dst.as_mut_ptr(), &*src.as_ptr());
        dst.color_range = src.color_range;
        dst.color_primaries = src.color_primaries;
        dst.color_trc = src.color_trc;
        dst.colorspace = src.colorspace;
        dst.chroma_location = src.chroma_location;
    }
}

fn transfer_frame(src: &Video, format: Option<ffmpeg::format::Pixel>) -> Option<Video> {
    unsafe {
        let mut sw_frame = frame::Video::empty();
        if let Some(format) = format {
            sw_frame.set_format(format);
        }
        if av_hwframe_transfer_data(sw_frame.as_mut_ptr(), src.as_ptr(), 0) < 0 {
            return None;
        }
        finish_downloaded_frame(&mut sw_frame, src);
        Some(sw_frame)
    }
}

fn surface_bit_depth(src: &Video) -> Option<u8> {
    unsafe {
        let ctx = (*src.as_ptr()).hw_frames_ctx;
        if ctx.is_null() || (*ctx).data.is_null() {
            return None;
        }
        let frames = (*ctx).data.cast::<AVHWFramesContext>();
        pixel_luma_depth(ffmpeg::format::Pixel::from((*frames).sw_format))
    }
}

fn download_vaapi_frame(src: &Video) -> Result<Video, &'static str> {
    if surface_bit_depth(src).is_some_and(|depth| depth > 8) {
        return Err("VAAPI 10-bit surface");
    }
    if let Some(frame) = transfer_frame(src, Some(ffmpeg::format::Pixel::NV12))
        && frame.format() == ffmpeg::format::Pixel::NV12
    {
        return Ok(frame);
    }
    match transfer_frame(src, None) {
        Some(frame)
            if matches!(
                frame.format(),
                ffmpeg::format::Pixel::NV12 | ffmpeg::format::Pixel::YUV420P
            ) =>
        {
            Ok(frame)
        }
        Some(frame) if pixel_luma_depth(frame.format()).is_some_and(|depth| depth > 8) => {
            Err("VAAPI 10-bit surface")
        }
        _ => Err("VAAPI NV12 download failed"),
    }
}

impl Drop for HwDevice {
    fn drop(&mut self) {
        if let Some(decoder) = self.decoder.as_mut() {
            unsafe { detach_callback(decoder.as_mut_ptr()) };
        }
        unsafe {
            if !self.ctx.is_null() {
                av_buffer_unref(&mut self.ctx);
            }
        }
    }
}

pub trait CodecContextExt {
    fn try_use_hw_device(self, device_type: AVHWDeviceType) -> Result<HwDevice, &'static str>
    where
        Self: Sized,
    {
        self.try_use_hw_device_with(device_type, None)
    }

    /// `vaapi_node` overrides [`resolve_vaapi_node`] for VAAPI. Other device
    /// types ignore it and keep FFmpeg's default device. The returned device
    /// owns the decoder, so dropping it cannot leave `get_format` pointing at
    /// freed callback state.
    fn try_use_hw_device_with(
        self,
        device_type: AVHWDeviceType,
        vaapi_node: Option<&str>,
    ) -> Result<HwDevice, &'static str>;
}

impl CodecContextExt for CodecVideo {
    fn try_use_hw_device_with(
        mut self,
        device_type: AVHWDeviceType,
        vaapi_node: Option<&str>,
    ) -> Result<HwDevice, &'static str> {
        let codec = self.codec().ok_or("no codec")?;

        unsafe {
            let Some(hw_config) = codec.hw_configs().find(|&config| {
                (*config).device_type == device_type
                    && (*config).methods & (AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32) == 1
            }) else {
                return Err("no hw config");
            };

            let mut resolved_node = None;
            let device_node = if device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI {
                let Some(resolved) = resolve_vaapi_node(
                    vaapi_node,
                    std::env::var("CAP_VAAPI_DEVICE").ok().as_deref(),
                ) else {
                    warn!("no VAAPI render node with a usable driver, using software decode");
                    return Err("vaapi render node unavailable");
                };
                if !Path::new(&resolved).exists() {
                    warn!(node = %resolved, "VAAPI render node is missing, using software decode");
                    return Err("vaapi render node unavailable");
                }
                info!(node = %resolved, "opening VAAPI decode device");
                resolved_node = Some(resolved.clone());
                Some(CString::new(resolved).map_err(|_| "vaapi render node path")?)
            } else {
                None
            };
            let device: *const c_char = device_node.as_deref().map(CStr::as_ptr).unwrap_or(null());

            let mut hw_device_ctx = null_mut();

            let gpu_frames =
                device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA && linux_gpu_frames();
            let mut options = null_mut();
            if gpu_frames {
                // Share the device's primary CUDA context with the renderer's
                // Vulkan interop and NVENC, so device pointers work across all.
                av_dict_set(&mut options, c"primary_ctx".as_ptr(), c"1".as_ptr(), 0);
            }
            let created =
                av_hwdevice_ctx_create(&mut hw_device_ctx, device_type, device, options, 0);
            av_dict_free(&mut options);
            if created < 0 {
                if device_type != AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI {
                    return Err("failed to create hw device context");
                }
                let error = resolved_node
                    .as_deref()
                    .map(vaapi_node_failure)
                    .unwrap_or("failed to create hw device context");
                warn!(code = created, "{error}, using software decode");
                return Err(error);
            }
            if gpu_frames {
                // Decoded surfaces now live in the frame cache instead of being
                // downloaded at once, so NVDEC's pool needs headroom. NVDEC
                // caps a decoder at 32 surfaces including the DPB (~16).
                (*self.as_mut_ptr()).extra_hw_frames = 12;
            }

            let referenced = av_buffer_ref(hw_device_ctx);
            if referenced.is_null() {
                av_buffer_unref(&mut hw_device_ctx);
                return Err("failed to reference hw device context");
            }

            let state = Arc::new(HwCallbackState {
                hw_format: (*hw_config).pix_fmt,
                software_fallback: AtomicBool::new(false),
                format_chosen: AtomicBool::new(false),
            });
            let context = self.as_mut_ptr();
            install_get_format(context, &state);
            (*context).hw_device_ctx = referenced;

            Ok(HwDevice {
                device_type,
                decoder: Some(self),
                ctx: hw_device_ctx,
                state,
                downloads: AtomicUsize::new(0),
            })
        }
    }
}

pub trait CodecExt {
    fn hw_configs(&self) -> impl Iterator<Item = *const AVCodecHWConfig>;
}

impl CodecExt for codec::codec::Codec {
    fn hw_configs(&self) -> impl Iterator<Item = *const AVCodecHWConfig> {
        let mut i = 0;

        std::iter::from_fn(move || {
            let config = unsafe { avcodec_get_hw_config(self.as_ptr(), i) };
            if config.is_null() {
                return None;
            }
            i += 1;
            Some(config)
        })
    }
}

// impl CodecContextExt for codec::encoder::video::Video {
//     fn try_use_hw_device(
//         &mut self,
//         device_type: AVHWDeviceType,
//         pix_fmt: Pixel,
//     ) -> Result<HwDevice, &'static str> {
//         unsafe {
//             let mut hw_device_ctx = null_mut();
//             if av_hwdevice_ctx_create(&mut hw_device_ctx, device_type, null(), null_mut(), 0) < 0 {
//                 return Err("failed to create hw device context");
//             }
//
//             let hw_frames_ref = av_hwframe_ctx_alloc(hw_device_ctx);
//             let frames_ctx = (*hw_frames_ref).data as *mut AVHWFramesContext;
//             (*frames_ctx).format = self.format().into();
//             (*frames_ctx).sw_format = AVPixelFormat::AV_PIX_FMT_NV12;
//             (*frames_ctx).width = self.width() as i32;
//             (*frames_ctx).height = self.height() as i32;
//             (*frames_ctx).initial_pool_size = 20;
//
//             av_hwframe_ctx_init(hw_frames_ref);
//
//             (*self.as_mut().as_mut_ptr()).hw_frames_ctx = av_buffer_ref(hw_frames_ref);
//
//             Ok(HwDevice {
//                 device_type,
//                 ctx: hw_device_ctx,
//                 pix_fmt,
//             })
//         }
//     }
// }

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpeg::sys::{avcodec_alloc_context3, avcodec_free_context};

    fn test_device(device_type: AVHWDeviceType, format: AVPixelFormat) -> HwDevice {
        HwDevice {
            device_type,
            decoder: None,
            ctx: null_mut(),
            state: Arc::new(HwCallbackState {
                hw_format: format,
                software_fallback: AtomicBool::new(false),
                format_chosen: AtomicBool::new(false),
            }),
            downloads: AtomicUsize::new(0),
        }
    }

    #[test]
    fn get_format_falls_back_to_software_when_hardware_setup_fails() {
        let offered = [
            AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
            AVPixelFormat::AV_PIX_FMT_YUV420P,
            AVPixelFormat::AV_PIX_FMT_NONE,
        ];
        let device = test_device(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
            AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
        );
        unsafe {
            let mut ctx = avcodec_alloc_context3(null());
            install_get_format(ctx, &device.state);
            assert_eq!(
                get_format(ctx, offered.as_ptr()),
                AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX
            );
            assert!(!device.is_software_fallback());
            assert!(device.format_chosen());
            // FFmpeg drops a hardware format whose setup failed and asks again.
            assert_eq!(
                get_format(ctx, offered[1..].as_ptr()),
                AVPixelFormat::AV_PIX_FMT_YUV420P
            );
            assert!(device.is_software_fallback());
            assert!(device.format_chosen());
            avcodec_free_context(&mut ctx);
        }
    }

    #[test]
    fn hw_format_is_stored_per_device() {
        let vaapi = test_device(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            AVPixelFormat::AV_PIX_FMT_VAAPI,
        );
        let cuda = test_device(
            AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            AVPixelFormat::AV_PIX_FMT_CUDA,
        );
        let vaapi_list = [
            AVPixelFormat::AV_PIX_FMT_VAAPI,
            AVPixelFormat::AV_PIX_FMT_YUV420P,
            AVPixelFormat::AV_PIX_FMT_NONE,
        ];
        let cuda_list = [
            AVPixelFormat::AV_PIX_FMT_CUDA,
            AVPixelFormat::AV_PIX_FMT_NV12,
            AVPixelFormat::AV_PIX_FMT_NONE,
        ];
        unsafe {
            let mut vaapi_ctx = avcodec_alloc_context3(null());
            let mut cuda_ctx = avcodec_alloc_context3(null());
            install_get_format(vaapi_ctx, &vaapi.state);
            install_get_format(cuda_ctx, &cuda.state);
            assert_eq!(
                get_format(vaapi_ctx, vaapi_list.as_ptr()),
                AVPixelFormat::AV_PIX_FMT_VAAPI
            );
            assert_eq!(
                get_format(cuda_ctx, cuda_list.as_ptr()),
                AVPixelFormat::AV_PIX_FMT_CUDA
            );
            assert_eq!(
                get_format(vaapi_ctx, vaapi_list[1..].as_ptr()),
                AVPixelFormat::AV_PIX_FMT_YUV420P
            );
            assert!(vaapi.is_software_fallback());
            assert!(vaapi.format_chosen());
            assert!(!cuda.is_software_fallback());
            assert!(cuda.format_chosen());
            assert_eq!(
                get_format(cuda_ctx, cuda_list.as_ptr()),
                AVPixelFormat::AV_PIX_FMT_CUDA
            );
            avcodec_free_context(&mut vaapi_ctx);
            avcodec_free_context(&mut cuda_ctx);
        }
    }

    fn hw_device_config(codec: &codec::codec::Codec, device_type: AVHWDeviceType) -> bool {
        codec.hw_configs().any(|config| unsafe {
            (*config).device_type == device_type
                && (*config).methods & (AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32) == 1
        })
    }

    fn opened_decoder_without_vaapi() -> codec::decoder::Video {
        const CANDIDATES: &[ffmpeg::codec::Id] = &[
            ffmpeg::codec::Id::RAWVIDEO,
            ffmpeg::codec::Id::PNG,
            ffmpeg::codec::Id::BMP,
            ffmpeg::codec::Id::MPEG1VIDEO,
            ffmpeg::codec::Id::MPEG2VIDEO,
        ];
        for id in CANDIDATES {
            let Some(codec) = ffmpeg::codec::decoder::find(*id) else {
                continue;
            };
            if hw_device_config(&codec, AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI) {
                continue;
            }
            let mut context = ffmpeg::codec::Context::new_with_codec(codec);
            unsafe {
                let raw = context.as_mut_ptr();
                (*raw).width = 16;
                (*raw).height = 16;
                (*raw).pix_fmt = AVPixelFormat::AV_PIX_FMT_YUV420P;
            }
            let opened = context
                .decoder()
                .open_as(codec)
                .and_then(|decoder| decoder.video());
            if let Ok(decoder) = opened {
                return decoder;
            }
        }
        panic!("no opened decoder whose configs lack VAAPI");
    }

    #[test]
    fn decoder_without_vaapi_config_is_rejected() {
        ffmpeg::init().unwrap();
        let decoder = opened_decoder_without_vaapi();
        match decoder.try_use_hw_device_with(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            Some("/dev/dri/renderD-cap-missing"),
        ) {
            Err(error) => assert_eq!(error, "no hw config"),
            Ok(_) => panic!("decoder without VAAPI opened a device"),
        }
    }

    #[test]
    fn h264_missing_render_node_does_not_open() {
        ffmpeg::init().unwrap();
        let h264 = ffmpeg::codec::decoder::find(ffmpeg::codec::Id::H264).unwrap();
        let decoder = ffmpeg::codec::Context::new_with_codec(h264)
            .decoder()
            .open_as(h264)
            .unwrap()
            .video()
            .unwrap();
        match decoder.try_use_hw_device_with(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            Some("/dev/dri/renderD-cap-missing"),
        ) {
            Ok(_device) => panic!("missing render node opened a VAAPI device"),
            Err(error) => assert!(
                matches!(
                    error,
                    "no hw config" | "vaapi render node unavailable" | "vaapi render node path"
                ),
                "{error}"
            ),
        }
    }

    #[test]
    fn vaapi_node_prefers_i915_and_skips_nvidia() {
        let hybrid = vec![
            (
                "/dev/dri/renderD128".to_string(),
                Some("nvidia".to_string()),
            ),
            ("/dev/dri/renderD129".to_string(), Some("i915".to_string())),
        ];
        assert_eq!(
            select_vaapi_node(hybrid).as_deref(),
            Some("/dev/dri/renderD129")
        );
        let amd = vec![
            (
                "/dev/dri/renderD128".to_string(),
                Some("nvidia".to_string()),
            ),
            (
                "/dev/dri/renderD129".to_string(),
                Some("amdgpu".to_string()),
            ),
        ];
        assert_eq!(
            select_vaapi_node(amd).as_deref(),
            Some("/dev/dri/renderD129")
        );
        let nvidia_only = vec![(
            "/dev/dri/renderD128".to_string(),
            Some("nvidia-drm".to_string()),
        )];
        assert!(select_vaapi_node(nvidia_only).is_none());
        for driver in PREFERRED_VAAPI_DRIVERS {
            assert!(vaapi_driver_rank(driver).is_some(), "{driver}");
        }
    }

    #[test]
    fn explicit_vaapi_node_overrides_the_scan() {
        assert_eq!(
            resolve_vaapi_node(Some("/dev/dri/renderD130"), None).as_deref(),
            Some("/dev/dri/renderD130")
        );
        assert_eq!(
            resolve_vaapi_node(None, Some("/dev/dri/renderD129")).as_deref(),
            Some("/dev/dri/renderD129")
        );
        assert_eq!(
            resolve_vaapi_node(Some("  "), Some(" \n")),
            select_vaapi_render_node()
        );
    }

    #[cfg(unix)]
    #[test]
    fn vaapi_permission_denied_comes_from_the_node_open() {
        use std::os::unix::fs::PermissionsExt;

        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Ok(entries) = std::fs::read_dir(&self.0) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if let Ok(metadata) = std::fs::metadata(&path) {
                            let mut permissions = metadata.permissions();
                            permissions.set_mode(0o644);
                            let _ = std::fs::set_permissions(&path, permissions);
                        }
                    }
                }
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("cap-vaapi-perm-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let _cleanup = Cleanup(dir.clone());
        let mut dir_permissions = std::fs::metadata(&dir).unwrap().permissions();
        dir_permissions.set_mode(0o700);
        std::fs::set_permissions(&dir, dir_permissions).unwrap();

        let path = dir.join("node");
        std::fs::write(&path, b"x").unwrap();
        let mut denied = std::fs::metadata(&path).unwrap().permissions();
        denied.set_mode(0o000);
        std::fs::set_permissions(&path, denied).unwrap();

        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
        {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                assert_eq!(
                    vaapi_node_failure(path.to_str().unwrap()),
                    "vaapi device permission denied"
                );
            }
            Ok(_) => {
                assert!(
                    effective_uid() == 0 || cap_dac_override(),
                    "mode 000 opened without root or CAP_DAC_OVERRIDE"
                );
            }
            Err(error) => panic!("opening a mode 000 node returned {error}"),
        }

        let missing = dir.join("missing");
        assert_eq!(
            vaapi_node_failure(missing.to_str().unwrap()),
            "failed to create hw device context"
        );
    }

    #[cfg(unix)]
    fn effective_uid() -> u32 {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        status
            .lines()
            .find_map(|line| {
                let rest = line.strip_prefix("Uid:")?;
                rest.split_whitespace().nth(1)?.parse().ok()
            })
            .unwrap_or(u32::MAX)
    }

    /// `CAP_DAC_OVERRIDE` is capability bit 1 in `CapEff`.
    #[cfg(unix)]
    fn cap_dac_override() -> bool {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let Some(hex) = status.lines().find_map(|line| line.strip_prefix("CapEff:")) else {
            return false;
        };
        let bits = u128::from_str_radix(hex.trim(), 16).unwrap_or(0);
        bits & (1 << 1) != 0
    }

    #[test]
    fn software_frame_is_kept_when_the_device_is_vaapi() {
        let device = test_device(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            AVPixelFormat::AV_PIX_FMT_VAAPI,
        );
        let frame = frame::Video::new(ffmpeg::format::Pixel::YUV420P, 16, 16);
        assert!(matches!(device.get_hwframe(&frame), Ok(None)));
        assert_eq!(device.downloads(), 0);
    }

    #[test]
    fn mismatched_hardware_format_is_not_cpu_readable() {
        let device = test_device(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            AVPixelFormat::AV_PIX_FMT_VAAPI,
        );
        let mut frame = frame::Video::empty();
        frame.set_format(ffmpeg::format::Pixel::CUDA);
        assert!(matches!(
            device.get_hwframe(&frame),
            Err("hardware frame format mismatch")
        ));
        assert_eq!(device.downloads(), 0);
    }

    #[test]
    fn p010_frame_uses_the_transfer_error() {
        let device = test_device(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            AVPixelFormat::AV_PIX_FMT_VAAPI,
        );
        let frame = frame::Video::new(ffmpeg::format::Pixel::P010LE, 16, 16);
        assert!(matches!(
            device.get_hwframe(&frame),
            Err("VAAPI 10-bit surface")
        ));
    }

    #[test]
    fn failed_non_vaapi_download_is_a_transfer_error() {
        let device = test_device(
            AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
            AVPixelFormat::AV_PIX_FMT_D3D11,
        );
        let mut frame = frame::Video::empty();
        frame.set_format(ffmpeg::format::Pixel::D3D11);
        assert!(matches!(
            device.get_hwframe(&frame),
            Err("hardware frame transfer failed")
        ));
        assert_eq!(device.downloads(), 0);
    }

    #[test]
    fn device_drop_detaches_the_callback_before_the_context_is_freed() {
        ffmpeg::init().unwrap();
        let codec = ffmpeg::codec::decoder::find(ffmpeg::codec::Id::RAWVIDEO).unwrap();
        let mut context = ffmpeg::codec::Context::new_with_codec(codec);
        unsafe {
            let raw = context.as_mut_ptr();
            (*raw).width = 16;
            (*raw).height = 16;
            (*raw).pix_fmt = AVPixelFormat::AV_PIX_FMT_YUV420P;
        }
        let decoder = context.decoder().open_as(codec).unwrap().video().unwrap();
        let state = Arc::new(HwCallbackState {
            hw_format: AVPixelFormat::AV_PIX_FMT_VAAPI,
            software_fallback: AtomicBool::new(false),
            format_chosen: AtomicBool::new(false),
        });
        let mut owned = HwDevice {
            device_type: AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            decoder: Some(decoder),
            ctx: null_mut(),
            state,
            downloads: AtomicUsize::new(0),
        };
        let state = Arc::clone(&owned.state);
        unsafe {
            install_get_format(owned.decoder.as_mut().unwrap().as_mut_ptr(), &state);
            assert!((*owned.video().as_ptr()).get_format.is_some());
        }
        drop(owned);
    }

    #[test]
    fn vaapi_surface_without_a_download_is_an_error() {
        ffmpeg::init().unwrap();
        let device = test_device(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            AVPixelFormat::AV_PIX_FMT_VAAPI,
        );
        let mut frame = frame::Video::empty();
        frame.set_format(ffmpeg::format::Pixel::VAAPI);
        unsafe {
            let raw = frame.as_mut_ptr();
            (*raw).width = 64;
            (*raw).height = 64;
        }
        assert!(matches!(
            device.get_hwframe(&frame),
            Err("VAAPI NV12 download failed")
        ));
        assert_eq!(device.downloads(), 0);
    }
}
