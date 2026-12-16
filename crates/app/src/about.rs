//! The About screen's rows (no Slint: unit-tested): libraries + licences, GPU encoders,
//! sandbox layers, Office engine. Same data as `spindle info --json` (`helper::gpu::machine_info`).

use spindle_core::versions::Library;
use spindle_helper::gpu::MachineInfo;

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
            // libarchive reports `3.8.7 zlib/1.3.1.zlib-ng liblzma/...`: its own version
            // first (the libraries inside have their own row).
            value: l.version.split_whitespace().next().unwrap_or("unknown").to_owned(),
            detail: format!("{} · {}", l.licence, l.source),
            ok: None,
        })
        .collect()
}

/// GPU encoders: working ones first, then the rest in grey: an encoder for a GPU this
/// computer doesn't have is normal (videos use the CPU), not a fault. A failed probe is one
/// row saying the CPU is used.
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
            value: if e.ok { "works".into() } else { "not available".into() },
            detail: e.detail.as_deref().map(reason).unwrap_or_default().to_owned(),
            ok: e.ok.then_some(true),
        })
        .collect();
    rows.sort_by_key(|r| r.ok != Some(true));
    rows
}

/// FFmpeg's readable part of a probe failure: "open: AVERROR(-38): `Function not
/// implemented`" -> "Function not implemented".
fn reason(detail: &str) -> &str {
    detail.split('`').nth(1).filter(|r| !r.trim().is_empty()).unwrap_or(detail)
}

/// Worker sandbox layers, as `spindle info` shows them.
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

/// The Office program per document group (same as `spindle info`), then any notes.
pub fn office(info: &MachineInfo) -> Vec<Row> {
    let o = &info.office;
    let mut rows: Vec<Row> = spindle_core::DocGroup::ALL
        .into_iter()
        .zip([
            ("Documents", "DOCX, ODT, RTF"),
            ("Spreadsheets", "XLSX, XLS, ODS"),
            ("Presentations", "PPTX, ODP"),
        ])
        .map(|(group, (name, formats))| match o.engine(group) {
            Some(app) => {
                let how = if app == spindle_core::OfficeApp::LibreOffice {
                    "LibreOffice"
                } else {
                    "Microsoft Office"
                };
                Row {
                    name: name.into(),
                    value: app.label().into(),
                    detail: format!("{formats} via {how}"),
                    ok: Some(true),
                }
            }
            None => Row {
                name: name.into(),
                value: "not detected".into(),
                detail: format!("{formats}: install Microsoft Office or LibreOffice"),
                ok: None,
            },
        })
        .collect();
    rows.extend(o.notes.iter().map(|n| Row {
        name: "Note".into(),
        value: String::new(),
        detail: n.clone(),
        ok: Some(false),
    }));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use spindle_core::gpu::{EncoderProbe, GpuApi, GpuReport, VideoCodec};
    use spindle_core::sandbox::Layer;

    fn info(encoders: Vec<EncoderProbe>, error: Option<&str>) -> MachineInfo {
        MachineInfo {
            office: spindle_core::OfficeInstall::default(),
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
        assert_eq!((rows[1].value.as_str(), rows[1].detail.as_str()), ("not available", "no device"));
        assert_eq!(rows[1].ok, None, "absent hardware is information, not a fault");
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
        let none = office(&info(Vec::new(), None));
        assert_eq!(none.len(), 3);
        assert!(none.iter().all(|r| r.value == "not detected"));
        let mut i = info(Vec::new(), None);
        i.office = spindle_core::OfficeInstall {
            word: true,
            libreoffice: Some("/opt/lo/program".into()),
            notes: vec!["n".into()],
            ..Default::default()
        };
        let rows = office(&i);
        let values: Vec<&str> = rows.iter().map(|r| r.value.as_str()).collect();
        assert_eq!(values, ["Word", "LibreOffice", "LibreOffice", ""]);
        assert_eq!(rows[3].detail, "n");
        let archive = Library {
            name: "libarchive",
            version: "3.8.7 zlib/1.3.1.zlib-ng liblzma/5.8.2".into(),
            licence: "BSD-2-Clause",
            source: "https://libarchive.org",
        };
        assert_eq!(libraries(&[archive])[0].value, "3.8.7");
    }

    #[test]
    fn probe_failures_read_plainly() {
        assert_eq!(reason("open: AVERROR(-38): `Function not implemented`"), "Function not implemented");
        assert_eq!(reason("no device"), "no device");
        assert_eq!(reason("odd `` quotes"), "odd `` quotes");
    }

    /// The About screen shows what `spindle info --json` reports (same function, same JSON).
    #[test]
    fn machine_info_round_trips_like_spindle_info() {
        let i = info(vec![probe("h264_qsv", true)], None);
        let json = serde_json::to_value(&i).unwrap();
        assert!(json.get("gpu").is_some() && json.get("sandbox").is_some());
        let back: MachineInfo = serde_json::from_value(json).unwrap();
        assert_eq!(sandbox(&back), sandbox(&i));
    }
}
