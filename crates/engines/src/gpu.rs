//! GPU encoder probe: test-encode one small frame with every hardware encoder this FFmpeg
//! build has (CLAUDE.md "GPU encoders"). Runs in its own process (`spindle --gpu-probe`): a
//! broken driver can crash or hang it without touching the helper.
//!
//! NVENC, QSV and AMF take frames from system memory (NV12); VAAPI needs them uploaded into
//! a VAAPI frame pool first.

use rsmpeg::avcodec::{AVCodec, AVCodecContext};
use rsmpeg::avutil::{AVFrame, ra};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use spindle_core::gpu::{CANDIDATES, EncoderProbe, GpuApi};
use std::ffi::CString;
use std::ptr;

const SIZE: i32 = 256;

/// Probe every hardware encoder compiled in. Encoders this build lacks aren't listed.
pub fn probe() -> Vec<EncoderProbe> {
    crate::ff::init();
    // Failing encoders log errors ("Cannot load nvcuda.dll", ...); the result says it all.
    // SAFETY: sets a global integer.
    unsafe { ffi::av_log_set_level(ffi::AV_LOG_QUIET) };
    CANDIDATES
        .iter()
        .filter_map(|&(name, codec, api)| {
            let cname = CString::new(name).expect("no NUL");
            let enc = AVCodec::find_encoder_by_name(&cname)?;
            let result = test_encode(&enc, api);
            Some(EncoderProbe {
                encoder: name.to_owned(),
                codec,
                api,
                ok: result.is_ok(),
                detail: result.err(),
            })
        })
        .collect()
}

/// A VAAPI frame pool on the default render node, owned for the encoder's lifetime.
pub(crate) struct HwFrames(*mut ffi::AVBufferRef);

// SAFETY: an AVBufferRef to a frames context may be used from any thread (FFmpeg refcounts
// atomically); the encoder that uses it lives on the same job thread.
unsafe impl Send for HwFrames {}

impl HwFrames {
    pub(crate) fn as_ptr(&self) -> *mut ffi::AVBufferRef {
        self.0
    }

    /// `sw` (NV12, the pool's size) copied into a GPU frame from the pool.
    pub(crate) fn upload(&self, sw: &AVFrame) -> Result<AVFrame, String> {
        let mut f = AVFrame::new();
        // SAFETY: valid frames context; the frame is filled from the pool.
        let r = unsafe { ffi::av_hwframe_get_buffer(self.0, f.as_mut_ptr(), 0) };
        if r < 0 {
            return Err(format!("GPU frame ({})", RsmpegError::from(r)));
        }
        f.hwframe_transfer_data(sw).map_err(|e| format!("upload: {e}"))?;
        f.set_pts(sw.pts);
        Ok(f)
    }
}

impl Drop for HwFrames {
    fn drop(&mut self) {
        // SAFETY: we hold one reference.
        unsafe { ffi::av_buffer_unref(&mut self.0) };
    }
}

/// A VAAPI NV12 frame pool of `width` x `height`.
pub(crate) fn vaapi_frames(width: i32, height: i32) -> Result<HwFrames, String> {
    // SAFETY: FFmpeg allocates the device and frame contexts; every reference we create is
    // released (the device's after the frames context took its own).
    unsafe {
        let mut device = ptr::null_mut();
        let r = ffi::av_hwdevice_ctx_create(
            &mut device,
            ffi::AV_HWDEVICE_TYPE_VAAPI,
            ptr::null(),
            ptr::null_mut(),
            0,
        );
        if r < 0 {
            return Err(format!("no VAAPI device ({})", RsmpegError::from(r)));
        }
        let frames = ffi::av_hwframe_ctx_alloc(device);
        ffi::av_buffer_unref(&mut device);
        if frames.is_null() {
            return Err("VAAPI frames context".into());
        }
        let ctx = (*frames).data as *mut ffi::AVHWFramesContext;
        (*ctx).format = ffi::AV_PIX_FMT_VAAPI;
        (*ctx).sw_format = ffi::AV_PIX_FMT_NV12;
        (*ctx).width = width;
        (*ctx).height = height;
        (*ctx).initial_pool_size = 4;
        let frames = HwFrames(frames);
        let r = ffi::av_hwframe_ctx_init(frames.0);
        if r < 0 {
            return Err(format!("VAAPI frame pool ({})", RsmpegError::from(r)));
        }
        Ok(frames)
    }
}

/// A grey NV12 test frame.
fn test_frame() -> Result<AVFrame, String> {
    let mut f = AVFrame::new();
    f.set_format(ffi::AV_PIX_FMT_NV12);
    f.set_width(SIZE);
    f.set_height(SIZE);
    f.alloc_buffer().map_err(|e| format!("frame: {e}"))?;
    // SAFETY: NV12 = luma plane of SIZE rows + interleaved chroma plane of SIZE/2 rows.
    unsafe {
        ptr::write_bytes(f.data[0], 128, f.linesize[0] as usize * SIZE as usize);
        ptr::write_bytes(f.data[1], 128, f.linesize[1] as usize * (SIZE / 2) as usize);
    }
    f.set_pts(0);
    Ok(f)
}

fn test_encode(codec: &AVCodec, api: GpuApi) -> Result<(), String> {
    let hw = if api == GpuApi::Vaapi { Some(vaapi_frames(SIZE, SIZE)?) } else { None };
    let mut enc = AVCodecContext::new(codec);
    // SAFETY: plain fields on an unopened context; the frames reference is the encoder's own.
    unsafe {
        let c = enc.as_mut_ptr();
        (*c).width = SIZE;
        (*c).height = SIZE;
        (*c).time_base = ra(1, 30);
        (*c).framerate = ra(30, 1);
        (*c).bit_rate = 1_000_000;
        (*c).gop_size = 30;
        (*c).max_b_frames = 0;
        (*c).pix_fmt = ffi::AV_PIX_FMT_NV12;
        if let Some(hw) = &hw {
            (*c).pix_fmt = ffi::AV_PIX_FMT_VAAPI;
            (*c).hw_frames_ctx = ffi::av_buffer_ref(hw.0);
        }
    }
    enc.open(None).map_err(|e| format!("open: {e}"))?;
    let sw = test_frame()?;
    let frame = match &hw {
        None => sw,
        Some(hw) => hw.upload(&sw)?,
    };
    enc.send_frame(Some(&frame)).map_err(|e| format!("encode: {e}"))?;
    enc.send_frame(None).map_err(|e| format!("flush: {e}"))?;
    let mut packets = 0;
    loop {
        match enc.receive_packet() {
            Ok(_) => packets += 1,
            Err(RsmpegError::EncoderDrainError | RsmpegError::EncoderFlushedError) => break,
            Err(e) => return Err(format!("encode: {e}")),
        }
    }
    if packets == 0 {
        return Err("no output".into());
    }
    Ok(())
}
