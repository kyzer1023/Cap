use std::{
    cell::Cell,
    ffi::{CStr, CString, c_char},
    path::Path,
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ffmpeg::{
    codec,
    frame::{self, Video},
    sys::{
        AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX, AVBufferRef, AVCodecContext, AVCodecHWConfig,
        AVHWDeviceType, AVPixelFormat, av_buffer_ref, av_buffer_unref, av_dict_free, av_dict_set,
        av_hwdevice_ctx_create, av_hwframe_transfer_data, avcodec_default_get_format,
        avcodec_get_hw_config,
    },
};
use tracing::{info, warn};

const VAAPI_DEFAULT_RENDER_NODE: &str = "/dev/dri/renderD128";

/// Render node VAAPI should open. An explicit path wins, then
/// `CAP_VAAPI_DEVICE`, then [`VAAPI_DEFAULT_RENDER_NODE`]. Blank values are
/// skipped so an empty override still reaches the default node.
pub fn resolve_vaapi_node(explicit: Option<&str>, from_env: Option<&str>) -> String {
    [explicit, from_env]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|path| !path.is_empty())
        .unwrap_or(VAAPI_DEFAULT_RENDER_NODE)
        .to_string()
}

fn kernel_driver(node: &Path) -> Option<String> {
    let name = node.file_name()?;
    let link =
        std::fs::read_link(Path::new("/sys/class/drm").join(name).join("device/driver")).ok()?;
    Some(link.file_name()?.to_string_lossy().into_owned())
}

/// NVIDIA has no VAAPI driver, and vgem/vkms are virtual. `None` still allows
/// a node that exists: sysfs may be missing, and device creation then fails
/// into the software fallback.
fn vaapi_kernel_driver_ok(driver: Option<&str>) -> bool {
    let Some(driver) = driver else {
        return true;
    };
    !(driver.starts_with("nvidia") || matches!(driver, "vgem" | "vkms"))
}

pub fn vaapi_node_usable(node: &Path) -> bool {
    node.exists() && vaapi_kernel_driver_ok(kernel_driver(node).as_deref())
}

thread_local! {
    static HW_PIX_FMT: Cell<AVPixelFormat> = const { Cell::new(AVPixelFormat::AV_PIX_FMT_NONE) };
}

unsafe extern "C" fn get_format(
    ctx: *mut AVCodecContext,
    pix_fmts: *const AVPixelFormat,
) -> AVPixelFormat {
    unsafe {
        let mut fmt = pix_fmts;

        loop {
            if *fmt == AVPixelFormat::AV_PIX_FMT_NONE {
                break;
            }

            if *fmt == HW_PIX_FMT.get() {
                set_software_fallback(ctx, false);
                return *fmt;
            }

            fmt = fmt.offset(1);
        }

        // When the hardware format's setup fails (a busy or reset media
        // engine), FFmpeg drops it from the list and asks again. Choosing
        // nothing here would fail every packet, so take FFmpeg's default
        // software format and keep decoding on the CPU.
        warn!(
            hw_pix_fmt = ?HW_PIX_FMT.get(),
            "Hardware decoder setup failed, falling back to software decode"
        );
        set_software_fallback(ctx, true);
        avcodec_default_get_format(ctx, pix_fmts)
    }
}

/// Records `get_format`'s latest choice in the [`HwDevice`] flag that
/// [`install_get_format`] put in the codec context's `opaque`.
unsafe fn set_software_fallback(ctx: *mut AVCodecContext, software: bool) {
    unsafe {
        if let Some(flag) = (*ctx).opaque.cast::<AtomicBool>().cast_const().as_ref() {
            flag.store(software, Ordering::Relaxed);
        }
    }
}

/// Points the codec context at [`get_format`] and at the flag it records the
/// chosen format in. The flag outlives the context as long as the context is
/// freed before the [`HwDevice`] holding the flag.
unsafe fn install_get_format(context: *mut AVCodecContext, software_fallback: &Arc<AtomicBool>) {
    unsafe {
        (*context).get_format = Some(get_format);
        (*context).opaque = Arc::as_ptr(software_fallback).cast_mut().cast();
    }
}

pub struct HwDevice {
    pub device_type: AVHWDeviceType,
    ctx: *mut AVBufferRef,
    software_fallback: Arc<AtomicBool>,
}

fn linux_gpu_frames() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("CAP_LINUX_GPU_FRAMES").as_deref() == Ok("1"))
}

impl HwDevice {
    /// Whether FFmpeg took a software format because the hardware setup
    /// failed, so the decoder is running on the CPU despite this device.
    pub fn is_software_fallback(&self) -> bool {
        self.software_fallback.load(Ordering::Relaxed)
    }

    /// `Ok(Some)` is a software frame downloaded from the device.
    /// `Ok(None)` means `src` is already the frame to use: it is software, or
    /// a CUDA surface left on the device.
    /// `Err` means a VAAPI surface could not be downloaded. The caller must
    /// not pass that surface to the CPU path.
    pub fn get_hwframe(&self, src: &Video) -> Result<Option<Video>, &'static str> {
        // Linux GPU render hosts keep CUDA frames on the device; the renderer
        // copies them device-to-device instead of via system memory.
        if self.device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA && linux_gpu_frames() {
            return Ok(None);
        }
        if src.format() != HW_PIX_FMT.get().into() {
            return Ok(None);
        }
        if self.device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI {
            // A VA surface is not a CPU frame. NV12 is what the existing
            // wgpu path already consumes; 4:2:0 is the same path. Anything
            // else fails the picture so playback reopens in software.
            return download_vaapi_frame(src).map(Some);
        }
        Ok(transfer_frame(src, None))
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

fn download_vaapi_frame(src: &Video) -> Result<Video, &'static str> {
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
        _ => Err("VAAPI NV12 download failed"),
    }
}

impl Drop for HwDevice {
    fn drop(&mut self) {
        unsafe {
            av_buffer_unref(&mut self.ctx);
        }
    }
}

pub trait CodecContextExt {
    fn try_use_hw_device(&mut self, device_type: AVHWDeviceType) -> Result<HwDevice, &'static str> {
        self.try_use_hw_device_with(device_type, None)
    }

    /// `vaapi_node` overrides [`resolve_vaapi_node`] for VAAPI. Other device
    /// types ignore it and keep FFmpeg's default device.
    fn try_use_hw_device_with(
        &mut self,
        device_type: AVHWDeviceType,
        vaapi_node: Option<&str>,
    ) -> Result<HwDevice, &'static str>;
}

impl CodecContextExt for codec::decoder::decoder::Decoder {
    fn try_use_hw_device_with(
        &mut self,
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

            let device_node = if device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI {
                let resolved = resolve_vaapi_node(
                    vaapi_node,
                    std::env::var("CAP_VAAPI_DEVICE").ok().as_deref(),
                );
                if !vaapi_node_usable(Path::new(&resolved)) {
                    return Err("vaapi render node unavailable");
                }
                info!(node = %resolved, "opening VAAPI decode device");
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
                return Err("failed to create hw device context");
            }
            if gpu_frames {
                // Decoded surfaces now live in the frame cache instead of being
                // downloaded at once, so NVDEC's pool needs headroom. NVDEC
                // caps a decoder at 32 surfaces including the DPB (~16).
                (*self.as_mut_ptr()).extra_hw_frames = 12;
            }

            HW_PIX_FMT.set((*hw_config).pix_fmt);

            let context = self.as_mut_ptr();
            let software_fallback = Arc::new(AtomicBool::new(false));

            install_get_format(context, &software_fallback);
            (*context).hw_device_ctx = av_buffer_ref(hw_device_ctx);

            Ok(HwDevice {
                device_type,
                ctx: hw_device_ctx,
                software_fallback,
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

//             let hw_frames_ref = av_hwframe_ctx_alloc(hw_device_ctx);
//             let frames_ctx = (*hw_frames_ref).data as *mut AVHWFramesContext;
//             (*frames_ctx).format = self.format().into();
//             (*frames_ctx).sw_format = AVPixelFormat::AV_PIX_FMT_NV12;
//             (*frames_ctx).width = self.width() as i32;
//             (*frames_ctx).height = self.height() as i32;
//             (*frames_ctx).initial_pool_size = 20;

//             av_hwframe_ctx_init(hw_frames_ref);

//             (*self.as_mut().as_mut_ptr()).hw_frames_ctx = av_buffer_ref(hw_frames_ref);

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

    #[test]
    fn get_format_falls_back_to_software_when_hardware_setup_fails() {
        HW_PIX_FMT.set(AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX);
        let offered = [
            AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX,
            AVPixelFormat::AV_PIX_FMT_YUV420P,
            AVPixelFormat::AV_PIX_FMT_NONE,
        ];
        let device = HwDevice {
            device_type: AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
            ctx: null_mut(),
            software_fallback: Arc::new(AtomicBool::new(false)),
        };
        unsafe {
            let mut ctx = avcodec_alloc_context3(null());
            install_get_format(ctx, &device.software_fallback);
            assert_eq!(
                get_format(ctx, offered.as_ptr()),
                AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX
            );
            assert!(!device.is_software_fallback());
            // FFmpeg drops a hardware format whose setup failed and asks again.
            assert_eq!(
                get_format(ctx, offered[1..].as_ptr()),
                AVPixelFormat::AV_PIX_FMT_YUV420P
            );
            assert!(device.is_software_fallback());
            avcodec_free_context(&mut ctx);
        }
    }

    fn hw_device_config(codec: &codec::codec::Codec, device_type: AVHWDeviceType) -> bool {
        codec.hw_configs().any(|config| unsafe {
            (*config).device_type == device_type
                && (*config).methods & (AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32) == 1
        })
    }

    #[test]
    fn mjpeg_has_no_vaapi_device_and_h264_falls_back_cleanly() {
        ffmpeg::init().unwrap();
        let mjpeg = ffmpeg::codec::decoder::find(ffmpeg::codec::Id::MJPEG).unwrap();
        assert!(!hw_device_config(
            &mjpeg,
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI
        ));
        let h264 = ffmpeg::codec::decoder::find(ffmpeg::codec::Id::H264).unwrap();
        let mut decoder = ffmpeg::codec::Context::new_with_codec(h264)
            .decoder()
            .open_as(h264)
            .unwrap()
            .video()
            .unwrap();
        // This FFmpeg may be built without VAAPI hwaccels. Either way a missing
        // render node, or a codec with no VAAPI method, must not succeed with
        // a device we cannot download from.
        match decoder.try_use_hw_device_with(
            AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            Some("/dev/dri/renderD-cap-missing"),
        ) {
            Ok(_device) => panic!("missing render node opened a VAAPI device"),
            Err(error) => assert!(
                matches!(
                    error,
                    "no hw config"
                        | "vaapi render node unavailable"
                        | "failed to create hw device context"
                ),
                "{error}"
            ),
        }
    }

    #[test]
    fn vaapi_render_node_defaults_to_render_d128() {
        assert_eq!(resolve_vaapi_node(None, None), "/dev/dri/renderD128");
        assert_eq!(
            resolve_vaapi_node(Some("  "), Some(" \n")),
            "/dev/dri/renderD128"
        );
        assert_eq!(
            resolve_vaapi_node(None, Some("/dev/dri/renderD129")),
            "/dev/dri/renderD129"
        );
        assert_eq!(
            resolve_vaapi_node(Some("/dev/dri/renderD129"), Some("/dev/dri/renderD128")),
            "/dev/dri/renderD129"
        );
    }

    #[test]
    fn vaapi_driver_rejects_nvidia_and_virtual_devices() {
        for driver in ["i915", "xe", "amdgpu", "radeon", "nouveau"] {
            assert!(vaapi_kernel_driver_ok(Some(driver)), "{driver}");
        }
        for driver in ["nvidia", "nvidia-drm", "vgem", "vkms"] {
            assert!(!vaapi_kernel_driver_ok(Some(driver)), "{driver}");
        }
        assert!(vaapi_kernel_driver_ok(None));
        assert!(!vaapi_node_usable(Path::new(
            "/dev/dri/renderD-cap-missing"
        )));
    }

    #[test]
    fn software_frame_is_kept_when_the_device_is_vaapi() {
        HW_PIX_FMT.set(AVPixelFormat::AV_PIX_FMT_VAAPI);
        let device = HwDevice {
            device_type: AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            ctx: null_mut(),
            software_fallback: Arc::new(AtomicBool::new(false)),
        };
        let frame = frame::Video::new(ffmpeg::format::Pixel::YUV420P, 16, 16);
        assert!(matches!(device.get_hwframe(&frame), Ok(None)));
        HW_PIX_FMT.set(AVPixelFormat::AV_PIX_FMT_NONE);
    }

    #[test]
    fn vaapi_surface_without_a_download_is_an_error() {
        ffmpeg::init().unwrap();
        HW_PIX_FMT.set(AVPixelFormat::AV_PIX_FMT_VAAPI);
        let device = HwDevice {
            device_type: AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            ctx: null_mut(),
            software_fallback: Arc::new(AtomicBool::new(false)),
        };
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
        HW_PIX_FMT.set(AVPixelFormat::AV_PIX_FMT_NONE);
    }
}
