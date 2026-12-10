//! GPU encoder probe results (CLAUDE.md "GPU encoders"): which hardware encoders work on
//! this machine, found by test-encoding one frame with each (engines), cached by the helper.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

/// Hardware encoding API (one per vendor/OS, CLAUDE.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuApi {
    /// NVIDIA, both OSes.
    Nvenc,
    /// Intel Quick Sync (libvpl), both OSes.
    Qsv,
    /// AMD, Windows.
    Amf,
    /// Intel + AMD, Linux.
    Vaapi,
}

/// Every hardware encoder Spindle knows, by FFmpeg name. A build has a subset (per OS).
pub const CANDIDATES: &[(&str, VideoCodec, GpuApi)] = &[
    ("h264_nvenc", VideoCodec::H264, GpuApi::Nvenc),
    ("hevc_nvenc", VideoCodec::Hevc, GpuApi::Nvenc),
    ("av1_nvenc", VideoCodec::Av1, GpuApi::Nvenc),
    ("h264_qsv", VideoCodec::H264, GpuApi::Qsv),
    ("hevc_qsv", VideoCodec::Hevc, GpuApi::Qsv),
    ("av1_qsv", VideoCodec::Av1, GpuApi::Qsv),
    ("h264_amf", VideoCodec::H264, GpuApi::Amf),
    ("hevc_amf", VideoCodec::Hevc, GpuApi::Amf),
    ("av1_amf", VideoCodec::Av1, GpuApi::Amf),
    ("h264_vaapi", VideoCodec::H264, GpuApi::Vaapi),
    ("hevc_vaapi", VideoCodec::Hevc, GpuApi::Vaapi),
    ("av1_vaapi", VideoCodec::Av1, GpuApi::Vaapi),
];

/// One encoder's probe result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderProbe {
    pub encoder: String,
    pub codec: VideoCodec,
    pub api: GpuApi,
    pub ok: bool,
    /// Why it failed (no device, driver too old, ...), for `spindle info` and logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What the helper caches in `<state>/gpu.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuReport {
    /// GPU drivers + Spindle binary at probe time; a change means probe again.
    pub fingerprint: String,
    pub encoders: Vec<EncoderProbe>,
    /// The probe process itself failed (crashed, hung, bad output): no encoder is used, and
    /// it isn't retried until the fingerprint changes (or `spindle info --reprobe`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl GpuReport {
    /// The encoder to use for `codec`, if any works: NVENC, then QSV, AMF, VAAPI (a laptop
    /// with an iGPU and an NVIDIA GPU encodes on the NVIDIA one).
    pub fn best(&self, codec: VideoCodec) -> Option<&EncoderProbe> {
        self.encoders.iter().filter(|e| e.ok && e.codec == codec).min_by_key(|e| e.api)
    }

    pub fn any_ok(&self) -> bool {
        self.encoders.iter().any(|e| e.ok)
    }

    /// `encoder` failed in a real job: don't pick it again (until the next probe).
    pub fn mark_failed(&mut self, encoder: &str, why: &str) {
        for e in self.encoders.iter_mut().filter(|e| e.encoder == encoder) {
            e.ok = false;
            e.detail = Some(why.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(encoder: &str, ok: bool) -> EncoderProbe {
        let &(_, codec, api) = CANDIDATES.iter().find(|c| c.0 == encoder).unwrap();
        EncoderProbe { encoder: encoder.into(), codec, api, ok, detail: None }
    }

    #[test]
    fn best_prefers_nvenc_and_skips_failures() {
        let r = GpuReport {
            fingerprint: "x".into(),
            encoders: vec![
                probe("h264_qsv", true),
                probe("h264_nvenc", true),
                probe("av1_nvenc", false),
                probe("av1_qsv", true),
            ],
            error: None,
        };
        assert_eq!(r.best(VideoCodec::H264).unwrap().encoder, "h264_nvenc");
        assert_eq!(r.best(VideoCodec::Av1).unwrap().encoder, "av1_qsv");
        assert!(r.best(VideoCodec::Hevc).is_none());
        assert!(r.any_ok());
        let mut r = r;
        r.mark_failed("h264_nvenc", "broke");
        assert_eq!(r.best(VideoCodec::H264).unwrap().encoder, "h264_qsv", "next vendor after a failure");
    }

    #[test]
    fn report_round_trips_as_json() {
        let r =
            GpuReport { fingerprint: "f".into(), encoders: vec![probe("hevc_vaapi", false)], error: None };
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains("\"api\":\"vaapi\"") && s.contains("\"codec\":\"hevc\""), "{s}");
        assert_eq!(serde_json::from_str::<GpuReport>(&s).unwrap(), r);
    }
}
