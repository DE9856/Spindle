//! The About screen's rows (no Slint: unit-tested): libraries + licences, GPU encoders,
//! sandbox layers, Office engine. Same data as `khepri info --json` (`helper::gpu::machine_info`).

use khepri_core::versions::Library;
use khepri_helper::gpu::MachineInfo;

/// One line: a name, its state, and a detail (licence, reason, source link).
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub name: String,
    pub value: String,
    pub detail: String,
    /// Shown as working (green) or not; `None` = plain information.
    pub ok: Option<bool>,
}

pub fn libraries(libs: &[Library]) -> Vec<Row> {
    libs.iter()
        .map(|l| Row {
            name: l.name.to_owned(),
            value: l.version.clone(),
            detail: format!("{} · {}", l.licence, l.source),
            ok: None,
        })
        .collect()
}

/// GPU encoders: working ones first; a failed probe is one row saying the CPU is used.
pub fn gpu(info: &MachineInfo) -> Vec<Row> {
    let r = &info.gpu;
    if let Some(e) = &r.error {
        return vec![Row {
            name: "GPU probe".into(),
            value: "failed".into(),
            detail: format!("{e}. Videos are encoded on the CPU."),
            ok: Some(false),
        }];
    }
    if r.encoders.is_empty() {
        return vec![Row {
            name: "GPU encoders".into(),
            value: "none in this build".into(),
            detail: String::new(),
            ok: None,
        }];
    }
    let mut rows: Vec<Row> = r
        .encoders
        .iter()
        .map(|e| Row {
            name: e.encoder.clone(),
            value: if e.ok { "works".into() } else { "unavailable".into() },
            detail: e.detail.clone().unwrap_or_default(),
            ok: Some(e.ok),
        })
        .collect();
    rows.sort_by_key(|r| r.ok != Some(true));
    rows
}

/// Worker sandbox layers, as `khepri info` shows them.
pub fn sandbox(info: &MachineInfo) -> Vec<Row> {
    info.sandbox
        .iter()
        .map(|l| Row {
            name: l.layer.replace('_', " "),
            value: if l.active { "active".into() } else { "missing".into() },
            detail: l.detail.clone(),
            ok: Some(l.active),
        })
        .collect()
}

/// Phase 6 adds document conversion (Office COM / LibreOffice when installed).
pub fn office() -> Row {
    Row {
        name: "Office documents".into(),
        value: "not detected".into(),
        detail: "DOCX, XLSX and PPTX conversion comes in a later version.".into(),
        ok: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use khepri_core::gpu::{EncoderProbe, GpuApi, GpuReport, VideoCodec};
    use khepri_core::sandbox::Layer;

    fn info(encoders: Vec<EncoderProbe>, error: Option<&str>) -> MachineInfo {
        MachineInfo {
            gpu: GpuReport { fingerprint: "x".into(), encoders, error: error.map(Into::into) },
            sandbox: vec![
                Layer { layer: "job_object".into(), active: true, detail: "ready".into() },
                Layer { layer: "low_integrity".into(), active: false, detail: "forced missing".into() },
            ],
        }
    }

    fn probe(name: &str, ok: bool) -> EncoderProbe {
        EncoderProbe {
            encoder: name.into(),
            codec: VideoCodec::H264,
            api: GpuApi::Qsv,
            ok,
            detail: (!ok).then(|| "no device".into()),
        }
    }

    #[test]
    fn gpu_rows_working_first() {
        let rows = gpu(&info(vec![probe("h264_nvenc", false), probe("h264_qsv", true)], None));
        assert_eq!(rows[0].name, "h264_qsv");
        assert_eq!((rows[0].value.as_str(), rows[0].ok), ("works", Some(true)));
        assert_eq!((rows[1].value.as_str(), rows[1].detail.as_str()), ("unavailable", "no device"));
        let failed = gpu(&info(vec![], Some("probe crashed")));
        assert_eq!(failed.len(), 1);
        assert!(failed[0].detail.contains("CPU"));
    }

    #[test]
    fn sandbox_and_libraries() {
        let rows = sandbox(&info(vec![], None));
        assert_eq!((rows[0].name.as_str(), rows[0].value.as_str()), ("job object", "active"));
        assert_eq!((rows[1].value.as_str(), rows[1].ok), ("missing", Some(false)));
        let ff = Library {
            name: "FFmpeg",
            version: "8.1".into(),
            licence: "LGPL-2.1-or-later",
            source: "https://ffmpeg.org",
        };
        let libs = libraries(&[ff]);
        assert_eq!(
            (libs[0].value.as_str(), libs[0].detail.as_str()),
            ("8.1", "LGPL-2.1-or-later · https://ffmpeg.org")
        );
        assert_eq!(office().value, "not detected");
    }

    /// The About screen shows what `khepri info --json` reports (same function, same JSON).
    #[test]
    fn machine_info_round_trips_like_khepri_info() {
        let i = info(vec![probe("h264_qsv", true)], None);
        let json = serde_json::to_value(&i).unwrap();
        assert!(json.get("gpu").is_some() && json.get("sandbox").is_some());
        let back: MachineInfo = serde_json::from_value(json).unwrap();
        assert_eq!(sandbox(&back), sandbox(&i));
    }
}
