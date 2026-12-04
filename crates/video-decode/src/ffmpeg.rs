use ffmpeg::{
    codec as avcodec,
    format::{self as avformat, context::input::PacketIter},
    frame as avframe,
    sys::{AVHWDeviceType, EAGAIN},
    util as avutil,
};
use ffmpeg_hw_device::{CodecContextExt, HwDevice};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tracing::*;

#[derive(Debug, Clone)]
pub struct HwDecoderCapabilities {
    pub max_width: u32,
    pub max_height: u32,
    pub supports_hw_decode: bool,
}

impl Default for HwDecoderCapabilities {
    fn default() -> Self {
        Self {
            max_width: 8192,
            max_height: 8192,
            supports_hw_decode: true,
        }
    }
}

static HW_CAPABILITIES: OnceLock<HwDecoderCapabilities> = OnceLock::new();

/// A picture the decoder could not produce. [`FrameError::HardwareTransfer`]
/// is a surface that never became a CPU frame. Callers reopen in software.
/// [`FrameError::Decode`] is a bitstream or demuxer failure and keeps the
/// existing hold-or-retry behaviour.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    Decode(ffmpeg::Error),
    HardwareTransfer,
}

impl FrameError {
    pub fn is_hardware_transfer(&self) -> bool {
        matches!(self, Self::HardwareTransfer)
    }
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Decode(error) => write!(formatter, "{error}"),
            Self::HardwareTransfer => formatter.write_str("hardware frame transfer failed"),
        }
    }
}

impl std::error::Error for FrameError {}

#[cfg(target_os = "windows")]
fn query_d3d11_video_decoder_capabilities() -> HwDecoderCapabilities {
    use windows::{
        Win32::{
            Foundation::HMODULE,
            Graphics::{
                Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
                Direct3D11::{
                    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
                    D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, D3D11_SDK_VERSION,
                    D3D11_VIDEO_DECODER_DESC, D3D11CreateDevice, ID3D11VideoDevice,
                },
                Dxgi::Common::DXGI_FORMAT_NV12,
            },
        },
        core::Interface,
    };

    let result: Result<HwDecoderCapabilities, String> = (|| {
        let selected = cap_d3d_adapter::select_capture_adapter(None)?;

        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                Some(&selected.adapter),
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .map_err(|e| {
                format!(
                    "D3D11CreateDevice failed on '{}': {e:?}",
                    selected.description
                )
            })?;
        }

        let device = device.ok_or("D3D11CreateDevice returned null")?;

        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| format!("Failed to get ID3D11VideoDevice: {e:?}"))?;

        let profiles = [
            D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
            D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
        ];

        let mut max_width = 4096u32;
        let mut max_height = 4096u32;
        let mut supports_hw = false;

        for profile in &profiles {
            let desc = D3D11_VIDEO_DECODER_DESC {
                Guid: *profile,
                SampleWidth: 8192,
                SampleHeight: 8192,
                OutputFormat: DXGI_FORMAT_NV12,
            };

            if let Ok(config_count) = unsafe { video_device.GetVideoDecoderConfigCount(&desc) } {
                if config_count > 0 {
                    supports_hw = true;
                    max_width = max_width.max(8192);
                    max_height = max_height.max(8192);
                }
            } else {
                let desc_4k = D3D11_VIDEO_DECODER_DESC {
                    Guid: *profile,
                    SampleWidth: 4096,
                    SampleHeight: 4096,
                    OutputFormat: DXGI_FORMAT_NV12,
                };

                if let Ok(config_count) =
                    unsafe { video_device.GetVideoDecoderConfigCount(&desc_4k) }
                    && config_count > 0
                {
                    supports_hw = true;
                }
            }
        }

        Ok(HwDecoderCapabilities {
            max_width,
            max_height,
            supports_hw_decode: supports_hw,
        })
    })();

    match result {
        Ok(caps) => {
            info!(
                "D3D11 video decoder capabilities: {}x{}, hw_decode={}",
                caps.max_width, caps.max_height, caps.supports_hw_decode
            );
            caps
        }
        Err(e) => {
            warn!("Failed to query D3D11 video decoder capabilities: {e}, using defaults");
            HwDecoderCapabilities::default()
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn query_d3d11_video_decoder_capabilities() -> HwDecoderCapabilities {
    HwDecoderCapabilities::default()
}

pub fn get_hw_decoder_capabilities() -> &'static HwDecoderCapabilities {
    HW_CAPABILITIES.get_or_init(query_d3d11_video_decoder_capabilities)
}

/// Whether a video's chroma is subsampled 4:2:0, the only layout hardware and
/// platform decoders hand frames back in. Sources with fuller chroma (an
/// import that kept a 4:4:4 stream) decode in software so none is lost.
/// `None` when neither the pixel format nor the codec configuration record
/// says, which callers treat like 4:2:0.
pub fn chroma_is_420(
    format: avformat::Pixel,
    parameters: &ffmpeg::ffi::AVCodecParameters,
) -> Option<bool> {
    if let Some(descriptor) = format.descriptor() {
        return Some(descriptor.log2_chroma_w() == 1 && descriptor.log2_chroma_h() == 1);
    }
    if parameters.extradata.is_null() || parameters.extradata_size <= 0 {
        return None;
    }
    let record = unsafe {
        std::slice::from_raw_parts(parameters.extradata, parameters.extradata_size as usize)
    };
    match parameters.codec_id {
        ffmpeg::ffi::AVCodecID::AV_CODEC_ID_H264 => avc_record_chroma_is_420(record),
        ffmpeg::ffi::AVCodecID::AV_CODEC_ID_HEVC => hevc_record_chroma_is_420(record),
        _ => None,
    }
}

fn pixel_luma_depth(format: avformat::Pixel) -> Option<u8> {
    let descriptor = format.descriptor()?;
    let depth = unsafe { (*descriptor.as_ptr()).comp[0].depth };
    u8::try_from(depth).ok().filter(|depth| *depth > 0)
}

/// Whether VAAPI must stay on software. A known pixel format uses its luma
/// component depth. Otherwise the AVC or HEVC configuration record decides.
/// `bits_per_coded_sample` is the MP4 visual sample entry (24 for ordinary
/// 8-bit H.264) and is not a bit depth. CUDA, D3D11VA, and VideoToolbox are
/// not gated by this.
fn bit_depth_above_8(
    format: avformat::Pixel,
    codec_id: ffmpeg::ffi::AVCodecID,
    extradata: &[u8],
) -> bool {
    if let Some(depth) = pixel_luma_depth(format) {
        return depth > 8;
    }
    let depth = match codec_id {
        ffmpeg::ffi::AVCodecID::AV_CODEC_ID_H264 => avc_bit_depth(extradata),
        ffmpeg::ffi::AVCodecID::AV_CODEC_ID_HEVC => hevc_bit_depth(extradata),
        _ => None,
    };
    depth.is_some_and(|depth| depth > 8)
}

/// The codec configuration record. `parameters` must be the struct owned by
/// the demuxer's stream parameters, not a copy of that pointer.
fn parameter_extradata(parameters: &ffmpeg::ffi::AVCodecParameters) -> &[u8] {
    if parameters.extradata.is_null() || parameters.extradata_size <= 0 {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(parameters.extradata, parameters.extradata_size as usize) }
}

/// `bitDepthLumaMinus8` in an `hvcC` record, the byte after `chromaFormat`.
/// The field is three bits. The codec range is `0..=6`; a larger value is
/// not a depth.
fn hevc_bit_depth(record: &[u8]) -> Option<u8> {
    if record.len() <= 17 || record[0] != 1 {
        return None;
    }
    let minus8 = record[17] & 0b111;
    if minus8 > 6 {
        return None;
    }
    Some(8 + minus8)
}

/// `bit_depth_luma_minus8` from the first SPS. Profiles below High are 8-bit.
fn avc_bit_depth(record: &[u8]) -> Option<u8> {
    const CHROMA_PROFILES: [u8; 13] =
        [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];
    if record.len() < 8 || record[0] != 1 || record[5] & 0x1f == 0 {
        return None;
    }
    let length = usize::from(u16::from_be_bytes([record[6], record[7]]));
    let sps = record.get(8..8 + length)?;
    let profile = *sps.get(1)?;
    if !CHROMA_PROFILES.contains(&profile) {
        return Some(8);
    }
    let mut bits = RbspBits::new(sps.get(4..)?);
    bits.exp_golomb()?;
    let chroma = bits.exp_golomb()?;
    if chroma == 3 {
        bits.read_bit()?;
    }
    // `bit_depth_luma_minus8` is `0..=6`. A malformed SPS can ue-code 248..=255,
    // and adding 8 to that byte overflows.
    let Ok(minus8) = u8::try_from(bits.exp_golomb()?) else {
        return None;
    };
    if minus8 > 6 {
        return None;
    }
    Some(8 + minus8)
}

/// `chromaFormat` in an `hvcC` record (ISO/IEC 14496-15 8.3.3.1).
fn hevc_record_chroma_is_420(record: &[u8]) -> Option<bool> {
    (record.len() > 16 && record[0] == 1).then(|| record[16] & 0b11 == 1)
}

/// `chroma_format_idc` from the first sequence parameter set in an `avcC`
/// record. Profiles below High carry no such field and are always 4:2:0.
fn avc_record_chroma_is_420(record: &[u8]) -> Option<bool> {
    const CHROMA_PROFILES: [u8; 13] =
        [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];
    if record.len() < 8 || record[0] != 1 || record[5] & 0x1f == 0 {
        return None;
    }
    let length = usize::from(u16::from_be_bytes([record[6], record[7]]));
    let sps = record.get(8..8 + length)?;
    let profile = *sps.get(1)?;
    if !CHROMA_PROFILES.contains(&profile) {
        return Some(true);
    }
    let mut bits = RbspBits::new(sps.get(4..)?);
    bits.exp_golomb()?;
    Some(bits.exp_golomb()? == 1)
}

struct RbspBits<'a> {
    data: &'a [u8],
    byte: usize,
    bit: u8,
    zeros: usize,
}

impl<'a> RbspBits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte: 0,
            bit: 0,
            zeros: 0,
        }
    }

    fn read_bit(&mut self) -> Option<u32> {
        if self.bit == 0 {
            if self.zeros >= 2 && self.data.get(self.byte) == Some(&3) {
                self.byte += 1;
                self.zeros = 0;
            }
            let current = *self.data.get(self.byte)?;
            self.zeros = if current == 0 { self.zeros + 1 } else { 0 };
        }
        let value = (self.data[self.byte] >> (7 - self.bit)) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.byte += 1;
        }
        Some(u32::from(value))
    }

    fn exp_golomb(&mut self) -> Option<u32> {
        let mut leading = 0;
        while self.read_bit()? == 0 {
            leading += 1;
            if leading > 31 {
                return None;
            }
        }
        let mut value = 0u32;
        for _ in 0..leading {
            value = (value << 1) | self.read_bit()?;
        }
        Some((1u32 << leading) - 1 + value)
    }
}

fn configure_software_threading(decoder: &mut avcodec::decoder::Decoder, width: u32, height: u32) {
    let pixel_count = (width as u64) * (height as u64);
    let cpu_count = num_cpus::get();

    // Frame threads refill their pipeline after every seek, so each extra
    // thread adds seek latency. Measured on a 3024x1964 recording, export
    // throughput stops improving at 4 threads while editor seeks keep slowing;
    // only 3840x2160 and larger sources still gain random-access speed up to 8.
    let thread_count = if pixel_count >= 3840 * 2160 {
        cpu_count.clamp(2, 8) as i32
    } else {
        cpu_count.clamp(2, 4) as i32
    };

    let thread_type = ffmpeg::sys::FF_THREAD_FRAME | ffmpeg::sys::FF_THREAD_SLICE;

    unsafe {
        let codec_ctx = decoder.as_mut_ptr();
        if !codec_ctx.is_null() {
            (*codec_ctx).thread_count = thread_count;
            (*codec_ctx).thread_type = thread_type;
        }
    }

    info!(
        "Software decode configured: {width}x{height}, thread_count={thread_count}, thread_type=frame+slice, cpus={cpu_count}"
    );
}

enum OpenedDecoder {
    Software(avcodec::decoder::Video),
    /// Owns the codec context together with the hardware callback state.
    Hardware(HwDevice),
}

pub struct FFmpegDecoder {
    input: DecoderInput,
    opened: OpenedDecoder,
    stream_index: usize,
    start_time: i64,
    /// Pictures and hard errors already pulled from the decoder, in order.
    /// The next [`Self::frames`] yields these before it receives again.
    primed: VecDeque<Primed>,
    /// Packets the demuxer already produced that the decoder has not accepted.
    replay: VecDeque<(usize, ffmpeg::Packet)>,
}

enum DecoderInput {
    File(avformat::context::Input),
    Segmented(cap_enc_ffmpeg::SegmentedInput),
    #[cfg(feature = "scripted")]
    Scripted(crate::scripted::Demuxer),
}

impl DecoderInput {
    fn input(&self) -> &avformat::context::Input {
        match self {
            Self::File(input) => input,
            Self::Segmented(input) => input.input(),
            #[cfg(feature = "scripted")]
            Self::Scripted(_) => unreachable!("scripted media has no container"),
        }
    }

    fn seek(&mut self, position: i64) -> Result<(), ffmpeg::Error> {
        match self {
            Self::File(input) => input.seek(position, ..position),
            Self::Segmented(input) => input.seek(position),
            #[cfg(feature = "scripted")]
            Self::Scripted(demuxer) => demuxer.seek(position),
        }
    }

    fn packets(&mut self) -> DecoderPackets<'_> {
        match self {
            Self::File(input) => DecoderPackets::File(input.packets()),
            Self::Segmented(input) => DecoderPackets::Segmented(input),
            #[cfg(feature = "scripted")]
            Self::Scripted(demuxer) => DecoderPackets::Scripted(demuxer),
        }
    }
}

enum DecoderPackets<'a> {
    File(PacketIter<'a>),
    Segmented(&'a mut cap_enc_ffmpeg::SegmentedInput),
    #[cfg(feature = "scripted")]
    Scripted(&'a mut crate::scripted::Demuxer),
}

impl Iterator for DecoderPackets<'_> {
    type Item = Result<(usize, ffmpeg::Packet), ffmpeg::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::File(packets) => packets
                .next()
                .map(|(stream, packet)| Ok((stream.index(), packet))),
            Self::Segmented(input) => {
                let mut packet = ffmpeg::Packet::empty();
                match input.read_packet(&mut packet) {
                    Ok(()) => Some(Ok((packet.stream(), packet))),
                    Err(ffmpeg::Error::Eof) => None,
                    Err(error) => Some(Err(error)),
                }
            }
            #[cfg(feature = "scripted")]
            Self::Scripted(_) => None,
        }
    }
}

pub fn open_fragmented_input(
    dir_path: &std::path::Path,
) -> Result<cap_enc_ffmpeg::SegmentedInput, String> {
    let init_segment = dir_path.join("init.mp4");
    if !init_segment.exists() {
        return Err(format!(
            "init.mp4 not found in fragmented directory: {}",
            dir_path.display()
        ));
    }
    let mut fragments = std::fs::read_dir(dir_path)
        .map_err(|error| format!("read fragmented directory / {error}"))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("read fragmented directory / {error}"))?;
    // exFAT stores macOS metadata in `._name` AppleDouble sidecars, which also
    // end in .m4s and would sort ahead of the real fragments.
    fragments.retain(|path| {
        path.extension().is_some_and(|extension| extension == "m4s")
            && !path
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().starts_with(b"._"))
    });
    cap_enc_ffmpeg::fragment_order::sort_fragment_paths(&mut fragments);
    if fragments.is_empty() {
        return Err(format!(
            "no .m4s segments found in fragmented directory: {}",
            dir_path.display()
        ));
    }
    cap_enc_ffmpeg::SegmentedInput::open(
        std::iter::once(init_segment.as_path()).chain(fragments.iter().map(PathBuf::as_path)),
    )
    .map_err(|error| format!("open fragmented video / {error}"))
}

fn open_decoder(
    input: &DecoderInput,
    software_threading: bool,
    width: u32,
    height: u32,
) -> Result<avcodec::decoder::Video, String> {
    let input_stream = input
        .input()
        .streams()
        .best(avutil::media::Type::Video)
        .ok_or_else(|| "no video stream".to_string())?;
    // avcodec_open2, which `.video()` calls, reads the thread settings, so
    // software threading must be configured on the unopened decoder.
    let mut decoder = avcodec::Context::from_parameters(input_stream.parameters())
        .map_err(|error| format!("decoder context / {error}"))?
        .decoder();
    cap_enc_ffmpeg::decode_limit::apply_decode_pixel_limit(&mut decoder);
    if software_threading {
        configure_software_threading(&mut decoder, width, height);
    }
    let mut decoder = decoder
        .video()
        .map_err(|error| format!("video decoder / {error}"))?;
    decoder.set_time_base(input_stream.time_base());
    Ok(decoder)
}

fn with_stream_parameters<T>(
    input: &DecoderInput,
    body: impl FnOnce(&ffmpeg::ffi::AVCodecParameters) -> T,
) -> Result<T, String> {
    let input_stream = input
        .input()
        .streams()
        .best(avutil::media::Type::Video)
        .ok_or_else(|| "no video stream".to_string())?;
    let owned = input_stream.parameters();
    Ok(body(unsafe { &*owned.as_ptr() }))
}

#[derive(Debug, PartialEq, Eq)]
enum ProbeAction {
    FeedAnother,
    KeepHardware,
    ReopenSoftware,
}

/// `stop` is demuxer EOF or a hard decode error. `EAGAIN` is not a choice.
/// Stopping before `get_format` reopens threaded software. The unthreaded
/// hardware context must not become the decoder for the rest of the file.
fn probe_action(format_chosen: bool, software: bool, stop: bool) -> ProbeAction {
    if !format_chosen && !stop {
        ProbeAction::FeedAnother
    } else if format_chosen && !software {
        ProbeAction::KeepHardware
    } else {
        ProbeAction::ReopenSoftware
    }
}

const MAX_PROBE_PACKETS: usize = 64;
const MAX_PROBE_BYTES: usize = 32 * 1024 * 1024;

fn probe_retention_full(packets: usize, bytes: usize) -> bool {
    packets >= MAX_PROBE_PACKETS || bytes >= MAX_PROBE_BYTES
}

fn is_eagain(error: &ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Other { errno } if *errno == EAGAIN)
}

enum Feed {
    /// The decoder accepted the packet. `output_error` means a later receive
    /// failed and that error is already queued after any pictures it produced.
    Accepted { output_error: bool },
    /// Send returned `EAGAIN` and the packet is still unsent.
    Pending,
    /// Send failed for a reason other than `EAGAIN`. The packet must not be
    /// submitted to this decoder again. The error is queued.
    Rejected,
}

enum Primed {
    Frame(avframe::Video),
    Error(ffmpeg::Error),
}

enum Pull {
    Frame,
    Again,
    Error,
}

trait PacketSink {
    fn sink_send(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error>;
    fn sink_receive(&mut self, frame: &mut avframe::Video) -> Result<(), ffmpeg::Error>;
}

impl PacketSink for HwDevice {
    fn sink_send(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
        self.send_packet(packet)
    }

    fn sink_receive(&mut self, frame: &mut avframe::Video) -> Result<(), ffmpeg::Error> {
        self.receive_frame(frame)
    }
}

impl PacketSink for avcodec::decoder::Video {
    fn sink_send(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
        self.send_packet(packet)
    }

    fn sink_receive(&mut self, frame: &mut avframe::Video) -> Result<(), ffmpeg::Error> {
        self.receive_frame(frame)
    }
}

fn pull_output(sink: &mut impl PacketSink, primed: &mut VecDeque<Primed>) -> Pull {
    let mut frame = avframe::Video::empty();
    match sink.sink_receive(&mut frame) {
        Ok(()) => {
            primed.push_back(Primed::Frame(frame));
            Pull::Frame
        }
        Err(error) if is_eagain(&error) || matches!(error, ffmpeg::Error::Eof) => Pull::Again,
        Err(error) => {
            primed.push_back(Primed::Error(error));
            Pull::Error
        }
    }
}

fn feed_packet(
    sink: &mut impl PacketSink,
    packet: &ffmpeg::Packet,
    primed: &mut VecDeque<Primed>,
) -> Feed {
    loop {
        match sink.sink_send(packet) {
            Ok(()) => loop {
                match pull_output(sink, primed) {
                    Pull::Frame => {}
                    Pull::Again => {
                        return Feed::Accepted {
                            output_error: false,
                        };
                    }
                    Pull::Error => return Feed::Accepted { output_error: true },
                }
            },
            Err(error) if is_eagain(&error) => match pull_output(sink, primed) {
                Pull::Frame => {}
                Pull::Again | Pull::Error => return Feed::Pending,
            },
            Err(error) => {
                primed.push_back(Primed::Error(error));
                return Feed::Rejected;
            }
        }
    }
}

enum ProbePacket {
    /// Accepted, or rejected, by this decoder. Only a new decoder replays it.
    Replay(ffmpeg::Packet),
    /// `EAGAIN`. This decoder may try once more. A new decoder replays it too.
    Retry(ffmpeg::Packet),
}

struct Negotiation {
    action: ProbeAction,
    held: Vec<ProbePacket>,
    primed: VecDeque<Primed>,
}

/// Feeds video packets until `get_format` chooses a pixel format, the demuxer
/// ends, decoding returns an error other than `EAGAIN`, or the retained video
/// prefix reaches 64 packets or 32 MiB. Packets from other streams are dropped.
///
/// The demuxer stays where the read stopped. A hardware choice keeps this
/// decoder. Anything else replays the retained video prefix into a threaded
/// software decoder and continues from the current demux position.
fn negotiate(
    device: &mut HwDevice,
    input: &mut DecoderInput,
    stream_index: usize,
) -> Result<Negotiation, String> {
    let mut held = Vec::new();
    let mut primed = VecDeque::new();
    let mut retained_bytes = 0usize;
    let mut stop = false;
    let mut bounded = false;
    let mut packets = input.packets();
    loop {
        if bounded
            || probe_action(device.format_chosen(), device.is_software_fallback(), stop)
                != ProbeAction::FeedAnother
        {
            break;
        }
        let Some(next) = packets.next() else {
            stop = true;
            continue;
        };
        let (index, packet) = next.map_err(|error| error.to_string())?;
        if index != stream_index {
            continue;
        }
        let bytes = packet.size();
        let feed = feed_packet(device, &packet, &mut primed);
        let output_error = matches!(feed, Feed::Accepted { output_error: true });
        let accepted = matches!(
            feed,
            Feed::Accepted {
                output_error: false
            }
        );
        held.push(if matches!(feed, Feed::Pending) {
            ProbePacket::Retry(packet)
        } else {
            ProbePacket::Replay(packet)
        });
        retained_bytes = retained_bytes.saturating_add(bytes);
        if !accepted {
            stop = true;
        }
        if !output_error && probe_retention_full(held.len(), retained_bytes) {
            bounded = true;
        }
    }
    let action = if bounded {
        ProbeAction::ReopenSoftware
    } else {
        probe_action(device.format_chosen(), device.is_software_fallback(), true)
    };
    Ok(Negotiation {
        action,
        held,
        primed,
    })
}

impl FFmpegDecoder {
    pub fn new(
        path: impl Into<PathBuf>,
        hw_device_type: Option<AVHWDeviceType>,
    ) -> Result<Self, String> {
        let path = path.into();

        #[cfg(feature = "scripted")]
        if let Some(state) = crate::scripted::lookup(&path) {
            let demuxer = crate::scripted::Demuxer::new(state, hw_device_type.is_some());
            return Ok(FFmpegDecoder {
                opened: OpenedDecoder::Software(demuxer.open_decoder()?),
                start_time: demuxer.start_time(),
                input: DecoderInput::Scripted(demuxer),
                stream_index: 0,
                primed: VecDeque::new(),
                replay: VecDeque::new(),
            });
        }

        let input = if path.is_dir() {
            DecoderInput::Segmented(open_fragmented_input(&path)?)
        } else {
            DecoderInput::File(
                cap_enc_ffmpeg::decode_limit::open_input(&path)
                    .map_err(|e| format!("open file / {e}"))?,
            )
        };

        Self::from_input(input, hw_device_type, get_hw_decoder_capabilities(), None)
    }

    pub fn new_relocatable<'a>(
        source: &cap_enc_ffmpeg::RelocatableSource,
        paths: impl IntoIterator<Item = &'a Path>,
        hw_device_type: Option<AVHWDeviceType>,
    ) -> Result<Self, String> {
        let input = cap_enc_ffmpeg::SegmentedInput::open_relocatable(source, paths)
            .map_err(|error| format!("open relocatable video / {error}"))?;
        Self::from_input(
            DecoderInput::Segmented(input),
            hw_device_type,
            get_hw_decoder_capabilities(),
            None,
        )
    }

    pub fn new_relocatable_interruptible<'a>(
        source: &cap_enc_ffmpeg::RelocatableSource,
        paths: impl IntoIterator<Item = &'a Path>,
        hw_device_type: Option<AVHWDeviceType>,
        interrupt: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, String> {
        let input = cap_enc_ffmpeg::SegmentedInput::open_relocatable_interruptible(
            source, paths, interrupt,
        )
        .map_err(|error| format!("open relocatable video / {error}"))?;
        Self::from_input(
            DecoderInput::Segmented(input),
            hw_device_type,
            get_hw_decoder_capabilities(),
            None,
        )
    }

    fn from_input(
        mut input: DecoderInput,
        hw_device_type: Option<AVHWDeviceType>,
        hw_caps: &HwDecoderCapabilities,
        vaapi_node: Option<&str>,
    ) -> Result<Self, String> {
        let (start_time, stream_index, width, height) = {
            let input_stream = input
                .input()
                .streams()
                .best(avutil::media::Type::Video)
                .ok_or_else(|| "no video stream".to_string())?;
            let (width, height) = unsafe {
                let parameters = input_stream.parameters().as_ptr();
                (
                    (*parameters).width.max(0) as u32,
                    (*parameters).height.max(0) as u32,
                )
            };
            (
                input_stream.start_time(),
                input_stream.index(),
                width,
                height,
            )
        };
        if let Some(limit) = cap_enc_ffmpeg::decode_limit::decode_pixel_limit()
            && i64::from(width) * i64::from(height) > limit
        {
            return Err(format!(
                "video is {width}x{height}, above the {limit}-pixel decode limit"
            ));
        }

        let exceeds_hw_limits =
            width > hw_caps.max_width || height > hw_caps.max_height || !hw_caps.supports_hw_decode;

        let mut primed = VecDeque::new();
        let mut replay = VecDeque::new();
        let opened = match hw_device_type {
            Some(_) if exceeds_hw_limits => {
                warn!(
                    "Video dimensions {width}x{height} exceed hardware decoder limits ({}x{}), using software decode",
                    hw_caps.max_width, hw_caps.max_height
                );
                OpenedDecoder::Software(open_decoder(&input, true, width, height)?)
            }
            Some(hw_device_type) => {
                let decoder = open_decoder(&input, false, width, height)?;
                let format = decoder.format();
                let (above_8, full_chroma) = with_stream_parameters(&input, |parameters| {
                    (
                        bit_depth_above_8(
                            format,
                            parameters.codec_id,
                            parameter_extradata(parameters),
                        ),
                        chroma_is_420(format, parameters) == Some(false),
                    )
                })?;
                if hw_device_type == AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI && above_8 {
                    info!("Video {width}x{height} is above 8-bit, using software decode");
                    return Ok(FFmpegDecoder {
                        opened: OpenedDecoder::Software(open_decoder(&input, true, width, height)?),
                        input,
                        stream_index,
                        start_time,
                        primed,
                        replay,
                    });
                }
                if full_chroma {
                    info!("Video {width}x{height} has full chroma, using software decode");
                    return Ok(FFmpegDecoder {
                        opened: OpenedDecoder::Software(open_decoder(&input, true, width, height)?),
                        input,
                        stream_index,
                        start_time,
                        primed,
                        replay,
                    });
                }
                match decoder.try_use_hw_device_with(hw_device_type, vaapi_node) {
                    Ok(mut device) => {
                        let negotiation = negotiate(&mut device, &mut input, stream_index)?;
                        if negotiation.action == ProbeAction::ReopenSoftware {
                            drop(device);
                            warn!(
                                "Hardware negotiation did not stay on the device, reopening with software threading"
                            );
                            let mut software = open_decoder(&input, true, width, height)?;
                            replay_retained(
                                &mut software,
                                negotiation.held.iter(),
                                stream_index,
                                &mut primed,
                                &mut replay,
                            );
                            OpenedDecoder::Software(software)
                        } else {
                            info!(
                                "Using hardware acceleration for {width}x{height} video (device: {:?})",
                                hw_device_type
                            );
                            primed = negotiation.primed;
                            replay = negotiation
                                .held
                                .into_iter()
                                .filter_map(|packet| match packet {
                                    ProbePacket::Retry(packet) => Some((stream_index, packet)),
                                    ProbePacket::Replay(_) => None,
                                })
                                .collect();
                            OpenedDecoder::Hardware(device)
                        }
                    }
                    Err(error) => {
                        warn!(
                            "Failed to enable hardware decoder: {error:?}, falling back to optimized software decode"
                        );
                        OpenedDecoder::Software(open_decoder(&input, true, width, height)?)
                    }
                }
            }
            None => OpenedDecoder::Software(open_decoder(&input, true, width, height)?),
        };

        Ok(FFmpegDecoder {
            input,
            opened,
            stream_index,
            start_time,
            primed,
            replay,
        })
    }

    pub fn reset(&mut self, requested_time: f32) -> Result<(), ffmpeg::Error> {
        use ffmpeg::rescale;
        // avformat rounds the target to the stream's tick, so a request just
        // before a keyframe landed on that keyframe, past the request. The
        // reader decodes forward to the request from wherever the seek lands.
        const SEEK_MARGIN_US: i64 = 2_000;
        let timestamp_us =
            ((f64::from(requested_time) * 1_000_000.0) as i64 - SEEK_MARGIN_US).max(0);
        let position = rescale::Rescale::rescale(&timestamp_us, (1, 1_000_000), rescale::TIME_BASE);

        match &mut self.opened {
            OpenedDecoder::Software(video) => video.flush(),
            OpenedDecoder::Hardware(device) => device.flush(),
        }
        self.input.seek(position)?;
        self.primed.clear();
        self.replay.clear();
        Ok(())
    }

    pub fn frames(&mut self) -> FramesIter<'_> {
        FramesIter {
            source: match &mut self.opened {
                OpenedDecoder::Software(video) => FrameSource::Plain(video),
                OpenedDecoder::Hardware(device) => FrameSource::Hardware(device),
            },
            packets: self.input.packets(),
            primed: &mut self.primed,
            replay: &mut self.replay,
            stream_index: self.stream_index,
            eof_sent: false,
        }
    }

    pub fn decoder(&self) -> &avcodec::decoder::Video {
        match &self.opened {
            OpenedDecoder::Software(video) => video,
            OpenedDecoder::Hardware(device) => device.video(),
        }
    }

    pub fn start_time(&self) -> i64 {
        self.start_time
    }

    /// Whether frames come from the hardware decoder. False once FFmpeg has
    /// fallen back to software because the hardware setup failed, which is
    /// only known after the first packet is decoded.
    pub fn is_hardware_accelerated(&self) -> bool {
        #[cfg(feature = "scripted")]
        if let DecoderInput::Scripted(demuxer) = &self.input {
            return demuxer.is_hardware();
        }
        match &self.opened {
            OpenedDecoder::Hardware(device) => !device.is_software_fallback(),
            OpenedDecoder::Software(_) => false,
        }
    }

    /// VAAPI surfaces downloaded to a CPU frame during this decoder's life.
    pub fn hardware_downloads(&self) -> usize {
        match &self.opened {
            OpenedDecoder::Hardware(device) => device.downloads(),
            OpenedDecoder::Software(_) => 0,
        }
    }
}

unsafe impl Send for FFmpegDecoder {}

enum FrameSource<'a> {
    Plain(&'a mut avcodec::decoder::Video),
    Hardware(&'a mut HwDevice),
}

pub struct FramesIter<'a> {
    source: FrameSource<'a>,
    packets: DecoderPackets<'a>,
    primed: &'a mut VecDeque<Primed>,
    replay: &'a mut VecDeque<(usize, ffmpeg::Packet)>,
    stream_index: usize,
    eof_sent: bool,
}

fn probe_packet(packet: &ProbePacket) -> &ffmpeg::Packet {
    match packet {
        ProbePacket::Replay(packet) | ProbePacket::Retry(packet) => packet,
    }
}

fn replay_retained<'a>(
    decoder: &mut avcodec::decoder::Video,
    packets: impl Iterator<Item = &'a ProbePacket>,
    stream_index: usize,
    primed: &mut VecDeque<Primed>,
    replay: &mut VecDeque<(usize, ffmpeg::Packet)>,
) {
    let mut pending = packets;
    loop {
        let Some(packet) = pending.next() else {
            break;
        };
        match feed_packet(decoder, probe_packet(packet), primed) {
            Feed::Accepted { .. } | Feed::Rejected => {}
            Feed::Pending => {
                replay.push_back((stream_index, probe_packet(packet).clone()));
                for packet in pending {
                    replay.push_back((stream_index, probe_packet(packet).clone()));
                }
                break;
            }
        }
    }
}

impl FramesIter<'_> {
    fn receive_frame(&mut self, frame: &mut avframe::Video) -> Result<(), ffmpeg::Error> {
        match &mut self.source {
            FrameSource::Plain(video) => video.receive_frame(frame),
            FrameSource::Hardware(device) => device.receive_frame(frame),
        }
    }

    fn send_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
        match &mut self.source {
            FrameSource::Plain(video) => video.send_packet(packet),
            FrameSource::Hardware(device) => device.send_packet(packet),
        }
    }

    fn send_eof(&mut self) -> Result<(), ffmpeg::Error> {
        match &mut self.source {
            FrameSource::Plain(video) => video.send_eof(),
            FrameSource::Hardware(device) => device.send_eof(),
        }
    }

    fn next_packet(&mut self) -> Option<Result<(usize, ffmpeg::Packet), ffmpeg::Error>> {
        if let Some(packet) = self.replay.pop_front() {
            return Some(Ok(packet));
        }
        self.packets.next()
    }

    fn publish(&self, frame: avframe::Video) -> Option<Result<avframe::Video, FrameError>> {
        match &self.source {
            FrameSource::Hardware(hw_device) => match hw_device.get_hwframe(&frame) {
                Ok(Some(downloaded)) => Some(Ok(downloaded)),
                Ok(None) => Some(Ok(frame)),
                Err(error) => {
                    warn!("hardware frame download failed: {error}");
                    Some(Err(FrameError::HardwareTransfer))
                }
            },
            FrameSource::Plain(_) => Some(Ok(frame)),
        }
    }

    pub fn decoder(&self) -> &avcodec::decoder::Video {
        match &self.source {
            FrameSource::Plain(video) => video,
            FrameSource::Hardware(device) => device.video(),
        }
    }

    /// [`FFmpegDecoder::is_hardware_accelerated`] while frames are read.
    pub fn is_hardware_accelerated(&self) -> bool {
        #[cfg(feature = "scripted")]
        if let DecoderPackets::Scripted(demuxer) = &self.packets {
            return demuxer.is_hardware();
        }
        match &self.source {
            FrameSource::Hardware(device) => !device.is_software_fallback(),
            FrameSource::Plain(_) => false,
        }
    }
}

impl<'a> Iterator for FramesIter<'a> {
    type Item = Result<avframe::Video, FrameError>;

    fn next(&mut self) -> Option<Self::Item> {
        #[cfg(feature = "scripted")]
        if let DecoderPackets::Scripted(demuxer) = &mut self.packets {
            return demuxer.next_frame();
        }

        if let Some(primed) = self.primed.pop_front() {
            return match primed {
                Primed::Frame(frame) => self.publish(frame),
                Primed::Error(error) => Some(Err(FrameError::Decode(error))),
            };
        }

        let mut frame = avframe::Video::empty();

        loop {
            match self.receive_frame(&mut frame) {
                Ok(()) => return self.publish(frame),
                Err(ffmpeg::Error::Eof) => {
                    return None;
                }
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => {}
                Err(error) => return Some(Err(FrameError::Decode(error))),
            }

            // Frame threads hold up to thread_count - 1 decoded frames; only
            // an end-of-stream signal drains them at the end of the input.
            let (stream_index, packet) = match self.next_packet() {
                Some(Ok(packet)) => packet,
                Some(Err(error)) => return Some(Err(FrameError::Decode(error))),
                None if self.eof_sent => return None,
                None => {
                    self.eof_sent = true;
                    match self.send_eof() {
                        Ok(()) => continue,
                        Err(ffmpeg::Error::Eof) => return None,
                        Err(error) => return Some(Err(FrameError::Decode(error))),
                    }
                }
            };

            if stream_index != self.stream_index {
                continue;
            };

            match self.send_packet(&packet) {
                Ok(_) => {}
                Err(ffmpeg::Error::Eof) => return None,
                Err(ffmpeg::Error::Other { errno }) if errno == EAGAIN => {}
                Err(error) => return Some(Err(FrameError::Decode(error))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_enc_ffmpeg::segmented_stream::{SegmentedVideoEncoder, SegmentedVideoEncoderConfig};
    use std::{fs::File, time::Duration};

    fn parameters_with_record(
        codec_id: ffmpeg::ffi::AVCodecID,
        record: &mut [u8],
    ) -> ffmpeg::ffi::AVCodecParameters {
        let mut parameters: ffmpeg::ffi::AVCodecParameters = unsafe { std::mem::zeroed() };
        parameters.codec_id = codec_id;
        parameters.extradata = record.as_mut_ptr();
        parameters.extradata_size = record.len() as i32;
        parameters
    }

    fn avc_record(sps: &[u8]) -> Vec<u8> {
        let mut record = vec![1, sps[1], 0, sps[3], 0xff, 0xe1];
        record.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        record.extend_from_slice(sps);
        record.extend_from_slice(&[1, 0, 2, 0x68, 0xce]);
        record
    }

    #[test]
    fn known_pixel_formats_say_whether_chroma_is_420() {
        let empty: ffmpeg::ffi::AVCodecParameters = unsafe { std::mem::zeroed() };
        for (format, expected) in [
            (avformat::Pixel::YUV420P, Some(true)),
            (avformat::Pixel::NV12, Some(true)),
            (avformat::Pixel::YUV420P10LE, Some(true)),
            (avformat::Pixel::YUV444P, Some(false)),
            (avformat::Pixel::YUV422P, Some(false)),
            (avformat::Pixel::None, None),
        ] {
            assert_eq!(chroma_is_420(format, &empty), expected, "{format:?}");
        }
    }

    #[test]
    fn avc_records_report_the_sequence_parameter_set_chroma() {
        // High 4:4:4 Predictive, seq_parameter_set_id 0, chroma_format_idc 3.
        let mut high_444 = avc_record(&[0x67, 244, 0, 31, 0b1001_0000]);
        // High, seq_parameter_set_id 0, chroma_format_idc 1.
        let mut high_420 = avc_record(&[0x67, 100, 0, 31, 0b1010_0000]);
        // Main carries no chroma_format_idc and is always 4:2:0.
        let mut main = avc_record(&[0x67, 77, 0, 31, 0b1000_0000]);
        let mut truncated = avc_record(&[0x67, 244, 0, 31]);
        for (record, expected) in [
            (&mut high_444, Some(false)),
            (&mut high_420, Some(true)),
            (&mut main, Some(true)),
            (&mut truncated, None),
        ] {
            let parameters =
                parameters_with_record(ffmpeg::ffi::AVCodecID::AV_CODEC_ID_H264, record);
            assert_eq!(chroma_is_420(avformat::Pixel::None, &parameters), expected);
        }
    }

    #[test]
    fn hevc_records_report_their_chroma_format() {
        for (chroma_format, expected) in [(1u8, Some(true)), (3, Some(false)), (2, Some(false))] {
            let mut record = vec![0u8; 23];
            record[0] = 1;
            record[16] = 0b1111_1100 | chroma_format;
            let parameters =
                parameters_with_record(ffmpeg::ffi::AVCodecID::AV_CODEC_ID_HEVC, &mut record);
            assert_eq!(chroma_is_420(avformat::Pixel::None, &parameters), expected);
        }
        let mut annex_b = vec![0, 0, 0, 1, 0x40, 0x01];
        let parameters =
            parameters_with_record(ffmpeg::ffi::AVCodecID::AV_CODEC_ID_HEVC, &mut annex_b);
        assert_eq!(chroma_is_420(avformat::Pixel::None, &parameters), None);
    }

    #[test]
    fn main10_and_high10_records_are_above_8_bit() {
        let none = ffmpeg::ffi::AVCodecID::AV_CODEC_ID_NONE;
        let h264 = ffmpeg::ffi::AVCodecID::AV_CODEC_ID_H264;
        let hevc = ffmpeg::ffi::AVCodecID::AV_CODEC_ID_HEVC;
        assert!(bit_depth_above_8(avformat::Pixel::YUV420P10LE, none, &[]));
        assert!(bit_depth_above_8(avformat::Pixel::P010LE, none, &[]));
        assert!(!bit_depth_above_8(avformat::Pixel::NV12, h264, &[]));
        assert!(!bit_depth_above_8(avformat::Pixel::YUV420P, h264, &[]));
        // No configuration record and an unknown format is not above 8-bit.
        // The MP4 sample-entry value 24 never reaches this parser.
        assert!(!bit_depth_above_8(avformat::Pixel::None, h264, &[]));

        let mut record = vec![0u8; 23];
        record[0] = 1;
        record[16] = 1;
        record[17] = 2;
        assert!(bit_depth_above_8(avformat::Pixel::None, hevc, &record));
        record[17] = 0;
        assert!(!bit_depth_above_8(avformat::Pixel::None, hevc, &record));
        record[17] = 6;
        assert!(bit_depth_above_8(avformat::Pixel::None, hevc, &record));
        record[17] = 7;
        assert!(!bit_depth_above_8(avformat::Pixel::None, hevc, &record));

        // High 10: profile 110, seq_parameter_set_id 0, chroma 4:2:0,
        // bit_depth_luma_minus8 2.
        let high10 = avc_record(&[0x67, 110, 0, 31, 0b1010_0110]);
        assert!(bit_depth_above_8(avformat::Pixel::None, h264, &high10));
    }

    #[test]
    fn malformed_avc_bit_depth_does_not_overflow() {
        let h264 = ffmpeg::ffi::AVCodecID::AV_CODEC_ID_H264;
        // ue(0), ue(1), then ue(255) and ue(248). Both sit in 248..=255, where
        // adding 8 overflows a byte.
        let two_fifty_five = avc_record(&[0x67, 100, 0, 31, 0xa0, 0x08, 0x00]);
        assert!(!bit_depth_above_8(
            avformat::Pixel::None,
            h264,
            &two_fifty_five
        ));
        let two_forty_eight = avc_record(&[0x67, 100, 0, 31, 0xa0, 0x1f, 0x20]);
        assert!(!bit_depth_above_8(
            avformat::Pixel::None,
            h264,
            &two_forty_eight
        ));
        let seven = avc_record(&[0x67, 100, 0, 31, 0xa1, 0x00]);
        assert!(!bit_depth_above_8(avformat::Pixel::None, h264, &seven));
        // ue(0), ue(1), ue(6) is the largest legal value and is 14-bit.
        let fourteen = avc_record(&[0x67, 100, 0, 31, 0xa3, 0x80]);
        assert!(bit_depth_above_8(avformat::Pixel::None, h264, &fourteen));
    }

    #[test]
    fn null_extradata_is_an_empty_config_slice() {
        let parameters: ffmpeg::ffi::AVCodecParameters = unsafe { std::mem::zeroed() };
        assert!(parameter_extradata(&parameters).is_empty());
    }

    #[test]
    fn probe_keeps_feeding_until_get_format_chooses() {
        assert_eq!(probe_action(false, false, false), ProbeAction::FeedAnother);
        assert_eq!(probe_action(false, true, false), ProbeAction::FeedAnother);
        assert_eq!(
            probe_action(false, false, true),
            ProbeAction::ReopenSoftware
        );
        assert_eq!(probe_action(false, true, true), ProbeAction::ReopenSoftware);
        assert_eq!(probe_action(true, false, true), ProbeAction::KeepHardware);
        assert_eq!(probe_action(true, true, false), ProbeAction::ReopenSoftware);
        assert_eq!(probe_action(true, true, true), ProbeAction::ReopenSoftware);
    }

    #[test]
    fn probe_retention_stops_at_the_packet_or_byte_bound() {
        assert!(!probe_retention_full(63, 1024));
        assert!(probe_retention_full(MAX_PROBE_PACKETS, 1024));
        assert!(probe_retention_full(1, MAX_PROBE_BYTES));
        assert!(!probe_retention_full(1, MAX_PROBE_BYTES - 1));
    }

    struct ScriptedSink {
        sends: Vec<Result<(), ffmpeg::Error>>,
        receives: Vec<Result<(), ffmpeg::Error>>,
    }

    impl PacketSink for ScriptedSink {
        fn sink_send(&mut self, _packet: &ffmpeg::Packet) -> Result<(), ffmpeg::Error> {
            self.sends.remove(0)
        }

        fn sink_receive(&mut self, _frame: &mut avframe::Video) -> Result<(), ffmpeg::Error> {
            self.receives.remove(0)
        }
    }

    #[test]
    fn hard_decode_errors_stay_in_order_and_are_not_retried() {
        ffmpeg::init().unwrap();
        let packet = ffmpeg::Packet::empty();
        let invalid = ffmpeg::Error::InvalidData;
        let again = ffmpeg::Error::Other {
            errno: ffmpeg::sys::EAGAIN,
        };

        let mut sink = ScriptedSink {
            sends: vec![Ok(())],
            receives: vec![Ok(()), Err(invalid)],
        };
        let mut primed = VecDeque::new();
        assert!(matches!(
            feed_packet(&mut sink, &packet, &mut primed),
            Feed::Accepted { output_error: true }
        ));
        assert!(matches!(primed.pop_front(), Some(Primed::Frame(_))));
        assert!(matches!(
            primed.pop_front(),
            Some(Primed::Error(ffmpeg::Error::InvalidData))
        ));

        let mut sink = ScriptedSink {
            sends: vec![Err(invalid)],
            receives: vec![],
        };
        let mut primed = VecDeque::new();
        assert!(matches!(
            feed_packet(&mut sink, &packet, &mut primed),
            Feed::Rejected
        ));
        assert!(matches!(
            primed.pop_front(),
            Some(Primed::Error(ffmpeg::Error::InvalidData))
        ));

        let mut sink = ScriptedSink {
            sends: vec![Err(again)],
            receives: vec![Err(again)],
        };
        let mut primed = VecDeque::new();
        assert!(matches!(
            feed_packet(&mut sink, &packet, &mut primed),
            Feed::Pending
        ));
        assert!(primed.is_empty());
    }

    #[test]
    fn nv12_chroma_row_includes_both_samples() {
        ffmpeg::init().unwrap();
        let nv12 = avframe::Video::new(avformat::Pixel::NV12, 8, 4);
        assert_eq!(plane_row_bytes(&nv12, 0), 8);
        assert_eq!(plane_row_bytes(&nv12, 1), 8);
        let planar = avframe::Video::new(avformat::Pixel::YUV420P, 8, 4);
        assert_eq!(plane_row_bytes(&planar, 1), 4);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn main10_delivers_10_bit_frames_in_software() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("main10.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=30",
                "-frames:v",
                "4",
                "-c:v",
                "libx265",
                "-pix_fmt",
                "yuv420p10le",
                "-profile:v",
                "main10",
                "-tag:v",
                "hvc1",
                "-x265-params",
                "log-level=error",
            ])
            .arg(&path)
            .status()
            .expect("spawn ffmpeg");
        assert!(status.success(), "ffmpeg main10 encode failed: {status}");
        let mut decoder =
            FFmpegDecoder::new(&path, Some(AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI)).unwrap();
        assert!(!decoder.is_hardware_accelerated());
        let pictures = decode_pictures(&mut decoder);
        assert_eq!(pictures.len(), 4);
        for picture in &pictures {
            let depth = pixel_luma_depth(picture.format).expect("bit depth");
            assert!(
                depth >= 10,
                "{:?} delivered at {depth} bits",
                picture.format
            );
            assert!(!picture.y.is_empty());
        }
        assert_eq!(decoder.hardware_downloads(), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn h264_mp4_with_coded_sample_depth_24_stays_vaapi_eligible() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("eight-bit.mp4");
        encode_libx264(&path, 160, 90, 4);
        let input = cap_enc_ffmpeg::decode_limit::open_input(&path).expect("open mp4");
        let stream = input
            .streams()
            .best(avutil::media::Type::Video)
            .expect("video stream");
        let owned = stream.parameters();
        let (coded, codec_id, extradata) = {
            let raw = unsafe { &*owned.as_ptr() };
            (
                raw.bits_per_coded_sample,
                raw.codec_id,
                parameter_extradata(raw).to_vec(),
            )
        };
        drop(owned);
        drop(input);
        let mut decoder =
            FFmpegDecoder::new(&path, Some(AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI)).unwrap();
        let format = decoder.decoder().format();
        let above = bit_depth_above_8(format, codec_id, &extradata);
        assert_eq!(
            coded, 24,
            "MP4 visual sample entry is 24 bits for 8-bit H.264"
        );
        assert!(
            !above,
            "{format:?} with bits_per_coded_sample={coded} must stay VAAPI-eligible"
        );
        let pictures = decode_pictures(&mut decoder);
        assert_eq!(pictures.len(), 4);
        for picture in &pictures {
            let depth = pixel_luma_depth(picture.format).expect("bit depth");
            assert!(depth <= 8, "{:?} delivered at {depth} bits", picture.format);
        }
    }

    #[test]
    fn rbsp_bits_skip_emulation_prevention_bytes() {
        let mut bits = RbspBits::new(&[0x00, 0x00, 0x03, 0x80]);
        for _ in 0..16 {
            assert_eq!(bits.read_bit(), Some(0));
        }
        assert_eq!(bits.read_bit(), Some(1));
        assert_eq!(RbspBits::new(&[0b0010_1000]).exp_golomb(), Some(4));
        assert_eq!(RbspBits::new(&[0x00]).exp_golomb(), None);
    }

    fn encode_segments(directory: &std::path::Path) {
        ffmpeg::init().unwrap();
        let mut encoder = SegmentedVideoEncoder::init(
            directory.to_path_buf(),
            cap_media_info::VideoInfo {
                pixel_format: cap_media_info::Pixel::NV12,
                width: 160,
                height: 120,
                time_base: ffmpeg::Rational(1, 1_000_000),
                frame_rate: ffmpeg::Rational(30, 1),
            },
            SegmentedVideoEncoderConfig::default(),
        )
        .unwrap();
        for index in 0..120 {
            let mut frame = avframe::Video::new(avformat::Pixel::NV12, 160, 120);
            frame.data_mut(0).fill(32 + (index % 192) as u8);
            frame.data_mut(1).fill(128);
            encoder
                .queue_frame(frame, Duration::from_micros(index * 1_000_000 / 30))
                .unwrap();
        }
        encoder.finish().unwrap();
        assert!(encoder.completed_segments().len() >= 2);
    }

    fn frame_data(frame: avframe::Video) -> (Option<i64>, Vec<u8>) {
        assert_eq!(frame.format(), avformat::Pixel::YUV420P);
        let mut bytes = Vec::new();
        for plane in 0..frame.planes() {
            for row in frame
                .data(plane)
                .chunks(frame.stride(plane))
                .take(frame.plane_height(plane) as usize)
            {
                bytes.extend_from_slice(&row[..frame.plane_width(plane) as usize]);
            }
        }
        (frame.timestamp().or_else(|| frame.pts()), bytes)
    }

    fn frames(decoder: &mut FFmpegDecoder) -> Vec<(Option<i64>, Vec<u8>)> {
        decoder
            .frames()
            .map(|frame| frame_data(frame.unwrap()))
            .collect()
    }

    #[test]
    fn fragmented_decoder_matches_combined_file_for_full_playback_and_seeks() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("segments");
        encode_segments(&source);
        let combined = directory.path().join("combined.mp4");
        let mut output = File::create(&combined).unwrap();
        std::io::copy(
            &mut File::open(source.join("init.mp4")).unwrap(),
            &mut output,
        )
        .unwrap();
        let mut paths = std::fs::read_dir(&source)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "m4s"))
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            std::io::copy(&mut File::open(path).unwrap(), &mut output).unwrap();
        }
        drop(output);
        let mut reference = FFmpegDecoder::new(combined, None).unwrap();
        let mut candidate = FFmpegDecoder::new(source, None).unwrap();
        assert_eq!(reference.start_time(), candidate.start_time());
        let expected = frames(&mut reference);
        assert!(!expected.is_empty());
        assert_eq!(frames(&mut candidate), expected);
        for time in [1.5, 0.0, 3.0, 0.5] {
            reference.reset(time).unwrap();
            candidate.reset(time).unwrap();
            let expected = frames(&mut reference);
            assert!(!expected.is_empty());
            assert_eq!(frames(&mut candidate), expected);
        }
    }

    #[test]
    fn fragmented_decoder_reads_past_fragment_999_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("segments");
        encode_segments(&source);
        let expected = frames(&mut FFmpegDecoder::new(&source, None).unwrap());
        let mut fragments = std::fs::read_dir(&source)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "m4s"))
            .collect::<Vec<_>>();
        cap_enc_ffmpeg::fragment_order::sort_fragment_paths(&mut fragments);
        let first_index = 1000 - fragments.len() as u64 / 2;
        let renamed = fragments
            .iter()
            .zip(first_index..)
            .map(|(path, index)| (path, source.join(format!("segment_{index:03}.m4s.renamed"))))
            .collect::<Vec<_>>();
        for (from, to) in &renamed {
            std::fs::rename(from, to).unwrap();
        }
        for (_, to) in &renamed {
            std::fs::rename(to, to.with_extension("")).unwrap();
        }
        assert!(source.join("segment_999.m4s").is_file());
        assert!(source.join("segment_1000.m4s").is_file());

        let actual = frames(&mut FFmpegDecoder::new(&source, None).unwrap());
        assert!(
            actual
                .windows(2)
                .all(|pair| pair[1].0.unwrap() > pair[0].0.unwrap())
        );
        assert_eq!(actual.len(), expected.len());
        assert_eq!(actual, expected);
    }

    #[test]
    fn fragmented_decoder_skips_apple_double_sidecars() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("segments");
        encode_segments(&source);
        let expected = frames(&mut FFmpegDecoder::new(&source, None).unwrap());
        let fragments = std::fs::read_dir(&source)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".m4s"))
            .collect::<Vec<_>>();
        for name in fragments {
            let sidecar = format!("._{}", name.to_string_lossy());
            std::fs::write(source.join(sidecar), b"\x00\x05\x16\x07").unwrap();
        }
        assert_eq!(
            frames(&mut FFmpegDecoder::new(&source, None).unwrap()),
            expected
        );
    }

    #[test]
    fn software_decoder_opens_with_frame_threads() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("segments");
        encode_segments(&source);
        // MediaCodec never exists on desktop, so with hardware-capable limits
        // it exercises the failed hardware fallback.
        for hw_device_type in [None, Some(AVHWDeviceType::AV_HWDEVICE_TYPE_MEDIACODEC)] {
            let input = DecoderInput::Segmented(open_fragmented_input(&source).unwrap());
            let decoder = FFmpegDecoder::from_input(
                input,
                hw_device_type,
                &HwDecoderCapabilities::default(),
                None,
            )
            .unwrap();
            assert!(matches!(decoder.opened, OpenedDecoder::Software(_)));
            let context = unsafe { &*decoder.decoder().as_ptr() };
            assert!(context.thread_count >= 2);
            assert_ne!(context.active_thread_type & ffmpeg::sys::FF_THREAD_FRAME, 0);
        }
    }

    #[test]
    fn threaded_decoder_drains_every_frame_at_end_of_input() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("segments");
        encode_segments(&source);
        let mut decoder = FFmpegDecoder::new(&source, None).unwrap();
        assert_eq!(frames(&mut decoder).len(), 120);
        decoder.reset(0.0).unwrap();
        assert_eq!(frames(&mut decoder).len(), 120);
    }

    #[test]
    fn relocatable_decoder_preserves_live_frames_and_seeks_after_publication() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        let retained = directory.path().join("retained");
        encode_segments(&original);
        let mut paths = std::fs::read_dir(&original)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into())
            .filter(|path: &PathBuf| path.extension().is_some_and(|extension| extension == "m4s"))
            .collect::<Vec<PathBuf>>();
        paths.sort();
        paths.insert(0, PathBuf::from("init.mp4"));
        let mut reference = FFmpegDecoder::new(&original, None).unwrap();
        let expected = frames(&mut reference);
        let mut seek_reference = Vec::new();
        for time in [1.5, 0.0, 3.0, 0.5] {
            reference.reset(time).unwrap();
            seek_reference.push(frames(&mut reference));
        }
        let expected_start = reference.start_time();
        drop(reference);

        let source = cap_enc_ffmpeg::RelocatableSource::new(original.clone()).unwrap();
        let mut candidate =
            FFmpegDecoder::new_relocatable(&source, paths.iter().map(PathBuf::as_path), None)
                .unwrap();
        assert_eq!(candidate.start_time(), expected_start);
        let mut actual = Vec::new();
        for (index, count) in [1, 17, 23, 19].into_iter().enumerate() {
            actual.extend(
                candidate
                    .frames()
                    .take(count)
                    .map(|frame| frame_data(frame.unwrap())),
            );
            assert!(
                source
                    .relocate(directory.path().join("missing/target"))
                    .is_err()
            );
            source
                .relocate(if index % 2 == 0 {
                    retained.clone()
                } else {
                    original.clone()
                })
                .unwrap();
        }
        actual.extend(frames(&mut candidate));
        assert_eq!(actual, expected);
        for (time, expected) in [1.5, 0.0, 3.0, 0.5].into_iter().zip(seek_reference) {
            source.relocate(retained.clone()).unwrap();
            candidate.reset(time).unwrap();
            source.relocate(original.clone()).unwrap();
            assert_eq!(frames(&mut candidate), expected);
        }
    }

    #[test]
    fn interruptible_video_rejects_cancel_before_registering_missing_sources() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        std::fs::create_dir(&original).unwrap();
        let source = cap_enc_ffmpeg::RelocatableSource::new(original.clone()).unwrap();
        let interrupt: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| true);
        let owner = Arc::downgrade(&interrupt);
        let error = FFmpegDecoder::new_relocatable_interruptible(
            &source,
            [Path::new("missing.mp4")],
            None,
            interrupt,
        )
        .err()
        .unwrap();
        assert!(error.contains("cancelled"));
        assert!(owner.upgrade().is_none());
        std::fs::rename(&original, directory.path().join("retained")).unwrap();
    }

    #[test]
    fn interruptible_video_stops_partial_registration_and_releases_ownership() {
        use std::{
            cell::Cell,
            sync::atomic::{AtomicBool, Ordering},
        };

        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("part.m4s"), b"not parsed before cancellation").unwrap();
        let source = cap_enc_ffmpeg::RelocatableSource::new(original.clone()).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let callback_cancelled = cancelled.clone();
        let interrupt: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || callback_cancelled.load(Ordering::Acquire));
        let owner = Arc::downgrade(&interrupt);
        let visited = Cell::new(0);
        let paths = vec![PathBuf::from("part.m4s"); 512];
        let inputs = paths.iter().enumerate().map(|(index, path)| {
            visited.set(index + 1);
            if index == 64 {
                cancelled.store(true, Ordering::Release);
            }
            path.as_path()
        });
        let error = FFmpegDecoder::new_relocatable_interruptible(&source, inputs, None, interrupt)
            .err()
            .unwrap();
        assert!(error.contains("cancelled"));
        assert!(visited.get() > 64 && visited.get() < paths.len());
        assert!(owner.upgrade().is_none());
        std::fs::rename(&original, directory.path().join("retained")).unwrap();
    }

    #[test]
    fn interruptible_video_retains_sticky_callback_until_decoder_drop() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        encode_segments(&original);
        let mut paths = std::fs::read_dir(&original)
            .unwrap()
            .map(|entry| PathBuf::from(entry.unwrap().file_name()))
            .filter(|path| path.extension().is_some_and(|extension| extension == "m4s"))
            .collect::<Vec<_>>();
        paths.sort();
        paths.insert(0, PathBuf::from("init.mp4"));
        let source = cap_enc_ffmpeg::RelocatableSource::new(original.clone()).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let callback_cancelled = cancelled.clone();
        let interrupt: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || callback_cancelled.load(Ordering::Acquire));
        let owner = Arc::downgrade(&interrupt);
        let mut decoder = FFmpegDecoder::new_relocatable_interruptible(
            &source,
            paths.iter().map(PathBuf::as_path),
            None,
            interrupt,
        )
        .unwrap();
        assert!(owner.upgrade().is_some());
        assert!(decoder.frames().next().unwrap().is_ok());
        cancelled.store(true, Ordering::Release);
        assert_eq!(decoder.reset(0.0), Err(ffmpeg::Error::Exit));
        cancelled.store(false, Ordering::Release);
        assert_eq!(decoder.reset(0.0), Err(ffmpeg::Error::Exit));
        assert!(matches!(
            decoder.frames().next(),
            Some(Err(FrameError::Decode(ffmpeg::Error::Exit)))
        ));
        drop(decoder);
        assert!(owner.upgrade().is_none());
        std::fs::rename(&original, directory.path().join("retained")).unwrap();
    }

    #[test]
    fn interruptible_video_releases_callback_when_input_open_fails() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("broken.mp4"), b"invalid video input").unwrap();
        let source = cap_enc_ffmpeg::RelocatableSource::new(original.clone()).unwrap();
        let interrupt: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
        let owner = Arc::downgrade(&interrupt);
        assert!(
            FFmpegDecoder::new_relocatable_interruptible(
                &source,
                [Path::new("broken.mp4")],
                None,
                interrupt,
            )
            .is_err()
        );
        assert!(owner.upgrade().is_none());
        std::fs::rename(&original, directory.path().join("retained")).unwrap();
    }

    #[test]
    fn interruptible_video_releases_callback_when_video_setup_fails() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original");
        std::fs::create_dir(&original).unwrap();
        let data_length = 24_000_u32;
        let mut wave = Vec::new();
        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&(36 + data_length).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&16_u32.to_le_bytes());
        wave.extend_from_slice(&1_u16.to_le_bytes());
        wave.extend_from_slice(&1_u16.to_le_bytes());
        wave.extend_from_slice(&48_000_u32.to_le_bytes());
        wave.extend_from_slice(&96_000_u32.to_le_bytes());
        wave.extend_from_slice(&2_u16.to_le_bytes());
        wave.extend_from_slice(&16_u16.to_le_bytes());
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&data_length.to_le_bytes());
        wave.resize(wave.len() + data_length as usize, 0);
        std::fs::write(original.join("audio.wav"), &wave).unwrap();
        let source = cap_enc_ffmpeg::RelocatableSource::new(original.clone()).unwrap();
        let interrupt: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
        let owner = Arc::downgrade(&interrupt);
        let error = FFmpegDecoder::new_relocatable_interruptible(
            &source,
            [Path::new("audio.wav")],
            None,
            interrupt,
        )
        .err()
        .unwrap();
        assert_eq!(error, "no video stream");
        assert!(owner.upgrade().is_none());
        std::fs::rename(&original, directory.path().join("retained")).unwrap();
    }

    #[test]
    fn fragmented_input_rejects_missing_init_and_empty_segments() {
        let directory = tempfile::tempdir().unwrap();
        assert!(open_fragmented_input(directory.path()).is_err());
        std::fs::write(directory.path().join("init.mp4"), b"invalid").unwrap();
        assert!(open_fragmented_input(directory.path()).is_err());
        std::fs::create_dir(directory.path().join("segment_001.m4s")).unwrap();
        assert!(open_fragmented_input(directory.path()).is_err());
    }

    #[test]
    fn large_420_video_opens_and_decodes() {
        ffmpeg::init().unwrap();
        let (width, height) = (8000, 6000);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("large.mkv");
        let codec = avcodec::encoder::find(avcodec::Id::MJPEG).unwrap();
        let mut output = avformat::output(&path).unwrap();
        let mut encoder = avcodec::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        encoder.set_width(width);
        encoder.set_height(height);
        encoder.set_format(avformat::Pixel::YUVJ420P);
        encoder.set_time_base((1, 30));
        let mut encoder = encoder.open_as(codec).unwrap();
        output.add_stream(codec).unwrap().set_parameters(&encoder);
        output.write_header().unwrap();
        let stream_time_base = output.stream(0).unwrap().time_base();
        let mut frame = avframe::Video::new(avformat::Pixel::YUVJ420P, width, height);
        for plane in 0..3 {
            frame
                .data_mut(plane)
                .fill(if plane == 0 { 90 } else { 128 });
        }
        frame.set_pts(Some(0));
        encoder.send_frame(&frame).unwrap();
        encoder.send_eof().unwrap();
        let mut packet = ffmpeg::Packet::empty();
        while encoder.receive_packet(&mut packet).is_ok() {
            packet.set_stream(0);
            packet.rescale_ts((1, 30), stream_time_base);
            packet.write_interleaved(&mut output).unwrap();
        }
        output.write_trailer().unwrap();

        let mut decoder = FFmpegDecoder::new(&path, None).unwrap();
        let frame = decoder.frames().next().unwrap().unwrap();
        assert_eq!((frame.width(), frame.height()), (width, height));
    }

    struct DecodedPicture {
        format: avformat::Pixel,
        pts: Option<i64>,
        width: u32,
        height: u32,
        packed: Vec<u8>,
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    }

    /// Bytes of one plane row. `plane_width` is in samples, and an NV12 chroma
    /// sample is a U/V pair, so the row is wider than the sample count.
    fn plane_row_bytes(frame: &avframe::Video, plane: usize) -> usize {
        let samples = frame.plane_width(plane) as usize;
        let step = frame
            .format()
            .descriptor()
            .and_then(|descriptor| {
                let components = unsafe { &(*descriptor.as_ptr()).comp };
                components
                    .iter()
                    .find(|component| component.plane == plane as i32 && component.step > 0)
                    .map(|component| component.step as usize)
            })
            .unwrap_or(1);
        samples * step
    }

    fn plane_rows(frame: &avframe::Video, plane: usize) -> Vec<u8> {
        let height = frame.plane_height(plane) as usize;
        let stride = frame.stride(plane);
        let row_bytes = plane_row_bytes(frame, plane).min(stride);
        frame
            .data(plane)
            .chunks(stride)
            .take(height)
            .flat_map(|row| row.iter().take(row_bytes).copied())
            .collect()
    }

    fn max_abs_diff(left: &[u8], right: &[u8]) -> u8 {
        left.iter()
            .zip(right)
            .map(|(left, right)| left.abs_diff(*right))
            .max()
            .unwrap_or(0)
    }

    fn assert_cpu_frame_close(frame: &avframe::Video, software: &DecodedPicture) {
        assert_eq!(frame.pts(), software.pts);
        assert_eq!(
            (frame.width(), frame.height()),
            (software.width, software.height)
        );
        let y = plane_rows(frame, 0);
        assert_eq!(y.len(), software.y.len());
        let y_diff = max_abs_diff(&y, &software.y);
        assert!(y_diff <= 4, "luma differs by {y_diff}");
        match frame.format() {
            avformat::Pixel::NV12 | avformat::Pixel::NV21 => {
                let uv = plane_rows(frame, 1);
                let interleaved: Vec<u8> = software
                    .u
                    .iter()
                    .zip(&software.v)
                    .flat_map(|(u, v)| [*u, *v])
                    .collect();
                assert_eq!(uv.len(), interleaved.len(), "NV12 chroma row width");
                let uv_diff = max_abs_diff(&uv, &interleaved);
                assert!(uv_diff <= 4, "chroma differs by {uv_diff}");
            }
            avformat::Pixel::YUV420P | avformat::Pixel::YUVJ420P => {
                let u = plane_rows(frame, 1);
                let v = plane_rows(frame, 2);
                assert_eq!(u.len(), software.u.len());
                assert_eq!(v.len(), software.v.len());
                let u_diff = max_abs_diff(&u, &software.u);
                let v_diff = max_abs_diff(&v, &software.v);
                assert!(
                    u_diff <= 4 && v_diff <= 4,
                    "chroma differs by {u_diff}/{v_diff}"
                );
            }
            other => panic!("hardware download returned {other:?}"),
        }
    }

    fn decoded_picture(frame: &avframe::Video) -> DecodedPicture {
        let mut packed = Vec::new();
        for plane in 0..frame.planes() {
            packed.extend(plane_rows(frame, plane));
        }
        let planes = frame.planes();
        DecodedPicture {
            format: frame.format(),
            pts: frame.pts(),
            width: frame.width(),
            height: frame.height(),
            y: plane_rows(frame, 0),
            u: if planes > 1 {
                plane_rows(frame, 1)
            } else {
                Vec::new()
            },
            v: if planes > 2 {
                plane_rows(frame, 2)
            } else {
                Vec::new()
            },
            packed,
        }
    }

    fn decode_pictures(decoder: &mut FFmpegDecoder) -> Vec<DecodedPicture> {
        decoder
            .frames()
            .map(|frame| decoded_picture(&frame.expect("decoded frame")))
            .collect()
    }

    fn open_with_node(
        path: &Path,
        hw: Option<AVHWDeviceType>,
        node: Option<&str>,
    ) -> FFmpegDecoder {
        let input =
            DecoderInput::File(cap_enc_ffmpeg::decode_limit::open_input(path).expect("open"));
        FFmpegDecoder::from_input(input, hw, get_hw_decoder_capabilities(), node).expect("decoder")
    }

    fn encode_libx264(path: &Path, width: u32, height: u32, count: usize) {
        let source = format!("testsrc2=size={width}x{height}:rate=30");
        let frames = count.to_string();
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                &source,
                "-frames:v",
                &frames,
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "18",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(path)
            .status()
            .expect("spawn ffmpeg");
        assert!(status.success(), "ffmpeg encode failed: {status}");
    }

    fn assert_software_fallback(path: &Path, node: Option<&str>, threaded: bool) {
        let mut software = open_with_node(path, None, None);
        let mut candidate =
            open_with_node(path, Some(AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI), node);
        assert!(!candidate.is_hardware_accelerated());
        if threaded {
            let threads = unsafe { (*candidate.decoder().as_ptr()).thread_count };
            assert!(threads >= 2, "software fallback thread_count={threads}");
        }
        let expected = decode_pictures(&mut software);
        let actual = decode_pictures(&mut candidate);
        assert!(!expected.is_empty());
        assert_eq!(actual.len(), expected.len());
        for (got, want) in actual.iter().zip(&expected) {
            assert_eq!(got.format, want.format);
            assert_eq!(got.pts, want.pts);
            assert_eq!(got.width, want.width);
            assert_eq!(got.height, want.height);
            assert_eq!(got.packed, want.packed);
        }
        assert!(!candidate.is_hardware_accelerated());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn vaapi_missing_device_matches_software_decode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.mkv");
        encode_libx264(&path, 320, 180, 8);
        let fake = directory.path().join("not-a-render-node");
        std::fs::write(&fake, b"not a drm node").unwrap();
        assert_software_fallback(&path, Some("/dev/dri/renderD-cap-missing"), true);
        assert_software_fallback(&path, Some(fake.to_str().expect("utf-8 path")), true);
        let mut software = open_with_node(&path, None, None);
        let mut candidate = FFmpegDecoder::new(&path, Some(AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI))
            .expect("default vaapi node");
        let expected = decode_pictures(&mut software);
        let frames: Vec<_> = candidate
            .frames()
            .map(|frame| frame.expect("decoded frame"))
            .collect();
        assert_eq!(frames.len(), expected.len());
        if candidate.hardware_downloads() == frames.len() {
            for (frame, want) in frames.iter().zip(&expected) {
                assert!(matches!(
                    frame.format(),
                    avformat::Pixel::NV12
                        | avformat::Pixel::NV21
                        | avformat::Pixel::YUV420P
                        | avformat::Pixel::YUVJ420P
                ));
                assert_cpu_frame_close(frame, want);
            }
        } else {
            assert_eq!(candidate.hardware_downloads(), 0);
            let threads = unsafe { (*candidate.decoder().as_ptr()).thread_count };
            assert!(threads >= 2, "software fallback thread_count={threads}");
            for (frame, want) in frames.iter().zip(&expected) {
                let got = decoded_picture(frame);
                assert_eq!(got.packed, want.packed);
                assert_eq!(got.format, want.format);
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn codec_without_vaapi_profile_matches_software_decode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("still.avi");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=gray:s=64x64:r=30",
                "-frames:v",
                "2",
                "-c:v",
                "mjpeg",
            ])
            .arg(&path)
            .status()
            .expect("spawn ffmpeg");
        assert!(status.success(), "ffmpeg mjpeg encode failed: {status}");
        assert_software_fallback(&path, Some("/dev/dri/renderD-cap-missing"), false);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum VaapiBenchmark {
        Hardware,
        SoftwareFallback,
    }

    /// A timed VAAPI run counts only when every frame was downloaded. Reporting
    /// fallback requires the same frames with no error and no download. A
    /// transfer error or a short decode is a failure.
    fn classify_vaapi_benchmark(
        failed: bool,
        downloads: usize,
        decoded: usize,
        frames: usize,
    ) -> Result<VaapiBenchmark, ()> {
        if !failed && downloads == decoded && decoded == frames && downloads > 0 {
            Ok(VaapiBenchmark::Hardware)
        } else if !failed && downloads == 0 && decoded == frames {
            Ok(VaapiBenchmark::SoftwareFallback)
        } else {
            Err(())
        }
    }

    #[test]
    fn vaapi_benchmark_rejects_a_failed_or_short_decode() {
        assert_eq!(
            classify_vaapi_benchmark(false, 60, 60, 60),
            Ok(VaapiBenchmark::Hardware)
        );
        assert_eq!(
            classify_vaapi_benchmark(false, 0, 60, 60),
            Ok(VaapiBenchmark::SoftwareFallback)
        );
        assert_eq!(classify_vaapi_benchmark(true, 0, 0, 60), Err(()));
        assert_eq!(classify_vaapi_benchmark(false, 0, 10, 60), Err(()));
        assert_eq!(classify_vaapi_benchmark(true, 0, 60, 60), Err(()));
        assert_eq!(classify_vaapi_benchmark(false, 30, 60, 60), Err(()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "benchmark; cargo test -p cap-video-decode --release --lib benchmark_linux_vaapi_decode -- --ignored --nocapture"]
    fn benchmark_linux_vaapi_decode() {
        let cpu = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
        let model = cpu
            .lines()
            .find(|line| line.starts_with("model name"))
            .unwrap_or("model name: unknown");
        let cpus = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1);
        println!("{model}");
        println!(
            "logical_cpus={cpus} debug_assertions={}",
            cfg!(debug_assertions)
        );
        let node = ffmpeg_hw_device::resolve_vaapi_node(
            None,
            std::env::var("CAP_VAAPI_DEVICE").ok().as_deref(),
        );
        println!("resolved_node={}", node.as_deref().unwrap_or("none"));
        println!("profile: cargo test --release (workspace release). warmup=3 n=15");

        let directory = tempfile::tempdir().unwrap();
        const WARMUP: usize = 3;
        const SAMPLES: usize = 15;
        for (label, width, height, frames) in [("1080p", 1920, 1080, 60), ("4k", 3840, 2160, 24)] {
            let path = directory.path().join(format!("{label}.mkv"));
            encode_libx264(&path, width, height, frames);
            let sample = |hw| -> (f64, usize, i32, usize, bool) {
                let start = std::time::Instant::now();
                let mut decoder = open_with_node(&path, hw, None);
                let threads = unsafe { (*decoder.decoder().as_ptr()).thread_count };
                let mut count = 0usize;
                let mut failed = false;
                for frame in decoder.frames() {
                    match frame {
                        Ok(frame) => {
                            std::hint::black_box(frame.pts());
                            count += 1;
                        }
                        Err(_) => {
                            failed = true;
                            break;
                        }
                    }
                }
                let downloads = decoder.hardware_downloads();
                let per_frame = if count == 0 {
                    0.0
                } else {
                    start.elapsed().as_secs_f64() * 1000.0 / count as f64
                };
                (per_frame, downloads, threads, count, failed)
            };
            let vaapi_run = |downloads: usize, count: usize, failed: bool| {
                classify_vaapi_benchmark(failed, downloads, count, frames)
                    == Ok(VaapiBenchmark::Hardware)
            };
            for _ in 0..WARMUP {
                sample(None);
            }
            let mut software = Vec::with_capacity(SAMPLES);
            let mut software_threads = 0;
            for _ in 0..SAMPLES {
                let (per_frame, downloads, threads, count, failed) = sample(None);
                assert!(!failed);
                assert_eq!(downloads, 0);
                assert_eq!(count, frames);
                software_threads = threads;
                software.push(per_frame);
            }
            software.sort_by(|left, right| left.partial_cmp(right).unwrap());
            let software_median = software[SAMPLES / 2];
            let node_label = node.as_deref().unwrap_or("none");
            let probe = sample(Some(AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI));
            if !vaapi_run(probe.1, probe.3, probe.4) {
                assert_eq!(
                    classify_vaapi_benchmark(probe.4, probe.1, probe.3, frames),
                    Ok(VaapiBenchmark::SoftwareFallback),
                    "VAAPI decode failed before a software fallback: failed={} decoded={}/{} downloads={}",
                    probe.4,
                    probe.3,
                    frames,
                    probe.1
                );
                println!(
                    "{label} {width}x{height} frames={frames} software_threads={software_threads} software_median_ms={software_median:.3} resolved_node={node_label} downloads=0 vaapi=unavailable fallback_threads={} n={SAMPLES}",
                    probe.2
                );
                continue;
            }
            for _ in 0..WARMUP {
                let again = sample(Some(AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI));
                assert!(vaapi_run(again.1, again.3, again.4));
            }
            let mut samples = Vec::with_capacity(SAMPLES);
            let mut vaapi_threads = probe.2;
            let mut downloads = probe.1;
            for _ in 0..SAMPLES {
                let (per_frame, download_count, thread_count, count, failed) =
                    sample(Some(AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI));
                assert!(vaapi_run(download_count, count, failed));
                vaapi_threads = thread_count;
                downloads = download_count;
                samples.push(per_frame);
            }
            samples.sort_by(|left, right| left.partial_cmp(right).unwrap());
            let vaapi = samples[SAMPLES / 2];
            println!(
                "{label} {width}x{height} frames={frames} software_threads={software_threads} software_median_ms={software_median:.3} resolved_node={node_label} downloads={downloads} vaapi_threads={vaapi_threads} vaapi_median_ms={vaapi:.3} software_over_vaapi={:.2}x n={SAMPLES}",
                software_median / vaapi
            );
        }
    }
}
