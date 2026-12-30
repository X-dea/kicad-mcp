//! PCB review and manufacturing exports and their layer selections.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use kicad_ipc_client::{BoardPlotConfig, BoardRenderConfig, DEFAULT_PCB_PLOT_LAYERS};
use kicad_ipc_proto as proto;
use proto::kiapi::{
    board::{
        jobs::{Board3DFormat, PlotDrillMarks, RenderSide},
        types::BoardLayer,
    },
    common::types::DocumentType,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{is_copper_layer, parse_board_layer};
use crate::{
    Session,
    session::{ExportOutputs, ExportTargetKind, ensure_job_succeeded, validate_export_target},
};

/// PCB export format.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PcbExportFormat {
    /// Single-page 2D SVG plot (file).
    Svg,
    /// 2D PNG layer plot (file; optional `dpi`, default `300`).
    Png,
    /// Orthographic top-side 3D PNG render (file; default `1600x1000`).
    RenderTop,
    /// Orthographic bottom-side 3D PNG render (file; default `1600x1000`).
    RenderBottom,
    /// Manufacturing Gerber files in `output_path` directory.
    Gerbers,
    /// Excellon NC drill files in `output_path` directory.
    Drill,
    /// Pick-and-place centroid CSV file.
    Position,
    /// 3D STEP model file.
    Step,
}

impl PcbExportFormat {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Png => "png",
            Self::RenderTop => "render_top",
            Self::RenderBottom => "render_bottom",
            Self::Gerbers => "gerbers",
            Self::Drill => "drill",
            Self::Position => "position",
            Self::Step => "step",
        }
    }
}

/// Silkscreen/layer preset for 2D `svg`/`png` plots when `layers` is omitted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum PcbExportSide {
    /// All copper layers bottom-to-top + `F.SilkS` + `Edge.Cuts` (default).
    #[default]
    Top,
    /// Top copper only (`F.Cu`) + `F.SilkS` + `Edge.Cuts`.
    TopOnly,
    /// All copper layers top-to-bottom + `B.SilkS` + `Edge.Cuts`, mirrored to
    /// read from the bottom side.
    Bottom,
    /// Bottom copper only (`B.Cu`) + `B.SilkS` + `Edge.Cuts`, mirrored to read
    /// from the bottom side.
    BottomOnly,
    /// All copper layers + both `B.SilkS` and `F.SilkS` + `Edge.Cuts`.
    All,
}

/// Request payload for PCB review and manufacturing exports.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PcbExportRequest {
    /// Active PCB handle.
    handle: String,
    /// Output file (`svg`, `png`, `render_*`, `position`, `step`) or directory
    /// (`gerbers`, `drill`), resolved relative to the project directory (not
    /// server cwd) unless absolute.
    output_path: String,
    /// Export format.
    format: PcbExportFormat,
    /// Explicit board layer enum names for `svg`, `png`, or `gerbers`.
    layers: Option<Vec<String>>,
    /// 2D plot layer preset (`top`, `top_only`, `bottom`, `bottom_only`, or
    /// `all`; default `top`) for `svg`/`png` when `layers` is omitted.
    side: Option<PcbExportSide>,
    /// Raster DPI for `png` (`72..=2400`, default `300`).
    dpi: Option<i32>,
    /// Image width in px for `render_top`/`render_bottom` (`1..=8192`, default
    /// `1600`).
    width: Option<i32>,
    /// Image height in px for `render_top`/`render_bottom` (`1..=8192`, default
    /// `1000`).
    height: Option<i32>,
}

impl Session {
    /// Exports PCB manufacturing or review artifacts (SVG, 2D PNG, orthographic
    /// top/bottom 3D PNG renders, Gerbers, Excellon drill, pick-and-place
    /// position CSV, or 3D STEP).
    pub(crate) fn pcb_export(&mut self, req: PcbExportRequest) -> Result<Value> {
        let PcbExportRequest {
            handle,
            output_path,
            format,
            layers,
            side,
            dpi,
            width,
            height,
        } = req;
        self.write_gate()?;
        if let Some(layer_list) = layers.as_deref() {
            ensure!(
                matches!(
                    format,
                    PcbExportFormat::Svg | PcbExportFormat::Png | PcbExportFormat::Gerbers
                ),
                "layers is only supported for `svg`, `png`, and `gerbers` formats"
            );
            ensure!(
                !layer_list.is_empty(),
                "layers must contain at least one board layer when provided"
            );
        }
        if side.is_some() {
            ensure!(
                matches!(format, PcbExportFormat::Svg | PcbExportFormat::Png),
                "side is only supported for `svg` and `png` formats"
            );
            ensure!(
                layers.is_none(),
                "provide either `side` or explicit `layers`, not both"
            );
        }
        if let Some(res) = dpi {
            ensure!(
                matches!(format, PcbExportFormat::Png),
                "dpi is only supported when format is `png`"
            );
            ensure!(
                (72..=2400).contains(&res),
                "dpi must be within 72..=2400, got {res}"
            );
        }
        if width.is_some() || height.is_some() {
            ensure!(
                matches!(
                    format,
                    PcbExportFormat::RenderTop | PcbExportFormat::RenderBottom
                ),
                "width and height are only supported for `render_top` and `render_bottom`"
            );
            if let Some(w) = width {
                ensure!(
                    (1..=8192).contains(&w),
                    "width must be within 1..=8192, got {w}"
                );
            }
            if let Some(h) = height {
                ensure!(
                    (1..=8192).contains(&h),
                    "height must be within 1..=8192, got {h}"
                );
            }
        }
        let board = self.require_document(&handle, DocumentType::DoctypePcb)?;
        let resolved = self.resolve_doc_path(&board, &output_path)?;
        let target_kind = if matches!(format, PcbExportFormat::Gerbers | PcbExportFormat::Drill) {
            ExportTargetKind::Directory { extension: None }
        } else {
            ExportTargetKind::File
        };
        validate_export_target(
            "pcb_export",
            format.as_str(),
            &output_path,
            &resolved,
            target_kind,
        )?;

        let requested_layers = layers
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|name| parse_board_layer(name))
            .collect::<Result<Vec<_>>>()?;

        let mut exported_layers: Vec<BoardLayer> = Vec::new();
        let (mut response, outputs) = self.run_export_job(
            &board,
            || ExportOutputs::prepare(&resolved, target_kind),
            |client, board, outputs| {
                let out_str = outputs.job_path();
                let mut plot = BoardPlotConfig::default();
                if matches!(format, PcbExportFormat::Svg | PcbExportFormat::Png) {
                    plot.drill_marks = PlotDrillMarks::PdmFull;
                }
                if !requested_layers.is_empty() {
                    plot.layers = requested_layers;
                } else if matches!(format, PcbExportFormat::Gerbers) {
                    // Select the manufacturing layers enabled on the board
                    // being exported.
                    plot.layers = client
                        .board_enabled_layers(board)?
                        .layers
                        .into_iter()
                        .filter_map(|raw| BoardLayer::try_from(raw).ok())
                        .filter(|&layer| is_gerber_manufacturing_layer(layer))
                        .collect();
                } else if matches!(format, PcbExportFormat::Svg | PcbExportFormat::Png) {
                    // Build painter's order across enabled copper layers (or
                    // single-side copper for `*_only` presets); mirror
                    // bottom-side views so `B.SilkS` reads forward like
                    // `render_bottom`.
                    let resolved_side = side.unwrap_or_default();
                    let enabled = client
                        .board_enabled_layers(board)?
                        .layers
                        .into_iter()
                        .filter_map(|raw| BoardLayer::try_from(raw).ok())
                        .collect::<Vec<_>>();
                    plot.layers = default_visual_plot_layers(&enabled, resolved_side)
                        .map_err(|err| kicad_ipc_client::Error::InvalidArgument(err.to_string()))?;
                    plot.mirror = matches!(
                        resolved_side,
                        PcbExportSide::Bottom | PcbExportSide::BottomOnly
                    );
                }
                if matches!(
                    format,
                    PcbExportFormat::Svg | PcbExportFormat::Png | PcbExportFormat::Gerbers
                ) {
                    exported_layers.clone_from(&plot.layers);
                }
                match format {
                    PcbExportFormat::Svg => client.export_board_svg(board, out_str, &plot),
                    PcbExportFormat::Png => {
                        client.export_board_png(board, out_str, &plot, Some(dpi.unwrap_or(300)))
                    }
                    PcbExportFormat::RenderTop | PcbExportFormat::RenderBottom => {
                        let cfg = BoardRenderConfig {
                            side: if matches!(format, PcbExportFormat::RenderBottom) {
                                RenderSide::RsBottom
                            } else {
                                RenderSide::RsTop
                            },
                            width: width.unwrap_or(1600),
                            height: height.unwrap_or(1000),
                        };
                        client.export_board_render(board, out_str, &cfg)
                    }
                    PcbExportFormat::Gerbers => client.export_board_gerbers(board, out_str, &plot),
                    PcbExportFormat::Drill => client.export_board_drill(board, out_str),
                    PcbExportFormat::Position => client.export_board_position(board, out_str),
                    PcbExportFormat::Step => {
                        client.export_board_3d(board, out_str, Board3DFormat::B3dStep)
                    }
                }
            },
        )?;
        ensure_job_succeeded("pcb_export", &response)?;
        let files = outputs.finish("pcb_export", &response.output_path)?;
        response.output_path = files.iter().map(|(path, _)| path.clone()).collect();
        let mut payload = proto::encode_typed_json(&response)?;
        let output_files = Value::Array(
            files
                .into_iter()
                .map(|(path, bytes)| json!({ "path": path, "bytes": bytes }))
                .collect(),
        );
        let obj = payload
            .as_object_mut()
            .context("expected a KiCad job response object")?;
        obj.insert("output_files".into(), output_files);
        if !exported_layers.is_empty() {
            obj.insert(
                "layers".into(),
                json!(
                    exported_layers
                        .iter()
                        .map(|layer| layer.as_str_name())
                        .collect::<Vec<_>>()
                ),
            );
        }
        Ok(payload)
    }
}

/// Orders enabled board layers for 2D visual review (`SVG`/`PNG`) according to
/// the requested `side` preset so solder mask shapes do not obscure copper and
/// top/bottom silkscreens do not collide by default.
fn default_visual_plot_layers(
    enabled_layers: &[BoardLayer],
    side: PcbExportSide,
) -> Result<Vec<BoardLayer>> {
    let enabled_set: HashSet<BoardLayer> = enabled_layers.iter().copied().collect();
    let mut copper: Vec<BoardLayer> = match side {
        PcbExportSide::TopOnly => {
            ensure!(
                enabled_set.contains(&BoardLayer::BlFCu),
                "pcb_export side `top_only` requires `BL_F_Cu` to be enabled on the board"
            );
            vec![BoardLayer::BlFCu]
        }
        PcbExportSide::BottomOnly => {
            ensure!(
                enabled_set.contains(&BoardLayer::BlBCu),
                "pcb_export side `bottom_only` requires `BL_B_Cu` to be enabled on the board"
            );
            vec![BoardLayer::BlBCu]
        }
        PcbExportSide::Top | PcbExportSide::Bottom | PcbExportSide::All => enabled_set
            .iter()
            .copied()
            .filter(|&l| is_copper_layer(l))
            .collect(),
    };
    if copper.is_empty() {
        return Ok(DEFAULT_PCB_PLOT_LAYERS.to_vec());
    }
    // BL_B_Cu (34) > ... > BL_F_Cu (3).
    match side {
        PcbExportSide::Bottom | PcbExportSide::BottomOnly => copper.sort_by_key(|&l| l as i32),
        PcbExportSide::Top | PcbExportSide::TopOnly | PcbExportSide::All => {
            copper.sort_by_key(|&l| std::cmp::Reverse(l as i32));
        }
    }
    let mut out = copper;
    let overlay: &[BoardLayer] = match side {
        PcbExportSide::Top | PcbExportSide::TopOnly => {
            &[BoardLayer::BlFSilkS, BoardLayer::BlEdgeCuts]
        }
        PcbExportSide::Bottom | PcbExportSide::BottomOnly => {
            &[BoardLayer::BlBSilkS, BoardLayer::BlEdgeCuts]
        }
        PcbExportSide::All => &[
            BoardLayer::BlBSilkS,
            BoardLayer::BlFSilkS,
            BoardLayer::BlEdgeCuts,
        ],
    };
    for &layer in overlay {
        if enabled_set.contains(&layer) {
            out.push(layer);
        }
    }
    Ok(out)
}

fn is_gerber_manufacturing_layer(layer: BoardLayer) -> bool {
    is_copper_layer(layer)
        || matches!(
            layer,
            BoardLayer::BlFSilkS
                | BoardLayer::BlBSilkS
                | BoardLayer::BlFMask
                | BoardLayer::BlBMask
                | BoardLayer::BlFPaste
                | BoardLayer::BlBPaste
                | BoardLayer::BlEdgeCuts
        )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use proto::kiapi::common::types::{DocumentSpecifier, ProjectSpecifier};

    use super::*;
    use crate::Config;

    #[test]
    fn pcb_export_rejects_layers_on_unsupported_formats_and_empty_layers() {
        let mut session = Session::new(Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create writable session");
        let base = |format, layers| PcbExportRequest {
            handle: "1".into(),
            output_path: "out/artifact".into(),
            format,
            layers,
            side: None,
            dpi: None,
            width: None,
            height: None,
        };

        for unsupported in [
            PcbExportFormat::RenderTop,
            PcbExportFormat::RenderBottom,
            PcbExportFormat::Drill,
            PcbExportFormat::Position,
            PcbExportFormat::Step,
        ] {
            let err = session
                .pcb_export(base(unsupported, Some(vec!["BL_F_Cu".into()])))
                .expect_err("layers must fail closed on unsupported export format");
            assert!(err.to_string().contains("layers is only supported"));
        }

        let empty_err = session
            .pcb_export(base(PcbExportFormat::Svg, Some(Vec::new())))
            .expect_err("empty layers list must fail closed");
        assert!(empty_err.to_string().contains("at least one board layer"));
    }

    #[test]
    fn pcb_export_rejects_file_and_directory_target_mismatches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let existing_file = dir.path().join("already.txt");
        fs::write(&existing_file, b"hi").expect("write existing file");
        let mut session = Session::new(Config {
            allow_writes: true,
            ..Default::default()
        })
        .expect("create writable session");
        let handle = session
            .remember(DocumentSpecifier {
                r#type: DocumentType::DoctypePcb as i32,
                project: Some(ProjectSpecifier {
                    name: "demo".into(),
                    path: dir.path().to_string_lossy().into_owned(),
                }),
                ..Default::default()
            })
            .expect("remember pcb")["handle"]
            .as_str()
            .expect("handle")
            .to_owned();

        let dir_for_file = session
            .pcb_export(PcbExportRequest {
                handle: handle.clone(),
                output_path: "out/dir/".into(),
                format: PcbExportFormat::Png,
                layers: None,
                side: None,
                dpi: None,
                width: None,
                height: None,
            })
            .expect_err("trailing slash must be rejected for png file export");
        assert!(dir_for_file.to_string().contains("output file path"));

        let file_for_dir = session
            .pcb_export(PcbExportRequest {
                handle,
                output_path: "already.txt".into(),
                format: PcbExportFormat::Gerbers,
                layers: None,
                side: None,
                dpi: None,
                width: None,
                height: None,
            })
            .expect_err("existing file must be rejected for gerbers directory export");
        assert!(file_for_dir.to_string().contains("output directory"));
    }

    #[test]
    fn default_visual_plot_layers_orders_four_layer_stackup_by_side_without_mask() {
        let enabled = vec![
            BoardLayer::BlFCu,
            BoardLayer::BlFMask,
            BoardLayer::BlBCu,
            BoardLayer::BlBMask,
            BoardLayer::BlIn1Cu,
            BoardLayer::BlFSilkS,
            BoardLayer::BlIn2Cu,
            BoardLayer::BlBSilkS,
            BoardLayer::BlEdgeCuts,
        ];
        assert_eq!(
            default_visual_plot_layers(&enabled, PcbExportSide::Top).expect("top preset"),
            vec![
                BoardLayer::BlBCu,
                BoardLayer::BlIn2Cu,
                BoardLayer::BlIn1Cu,
                BoardLayer::BlFCu,
                BoardLayer::BlFSilkS,
                BoardLayer::BlEdgeCuts,
            ]
        );
        assert_eq!(
            default_visual_plot_layers(&enabled, PcbExportSide::TopOnly).expect("top_only preset"),
            vec![
                BoardLayer::BlFCu,
                BoardLayer::BlFSilkS,
                BoardLayer::BlEdgeCuts,
            ]
        );
        assert_eq!(
            default_visual_plot_layers(&enabled, PcbExportSide::Bottom).expect("bottom preset"),
            vec![
                BoardLayer::BlFCu,
                BoardLayer::BlIn1Cu,
                BoardLayer::BlIn2Cu,
                BoardLayer::BlBCu,
                BoardLayer::BlBSilkS,
                BoardLayer::BlEdgeCuts,
            ]
        );
        assert_eq!(
            default_visual_plot_layers(&enabled, PcbExportSide::BottomOnly)
                .expect("bottom_only preset"),
            vec![
                BoardLayer::BlBCu,
                BoardLayer::BlBSilkS,
                BoardLayer::BlEdgeCuts,
            ]
        );
        assert_eq!(
            default_visual_plot_layers(&enabled, PcbExportSide::All).expect("all preset"),
            vec![
                BoardLayer::BlBCu,
                BoardLayer::BlIn2Cu,
                BoardLayer::BlIn1Cu,
                BoardLayer::BlFCu,
                BoardLayer::BlBSilkS,
                BoardLayer::BlFSilkS,
                BoardLayer::BlEdgeCuts,
            ]
        );
    }

    #[test]
    fn single_side_visual_plot_presets_fail_closed_when_requested_copper_layer_is_disabled() {
        let top_only_board = vec![
            BoardLayer::BlFCu,
            BoardLayer::BlFSilkS,
            BoardLayer::BlEdgeCuts,
        ];
        let bottom_err = default_visual_plot_layers(&top_only_board, PcbExportSide::BottomOnly)
            .expect_err("bottom_only must fail closed when BL_B_Cu is disabled");
        assert!(bottom_err.to_string().contains("BL_B_Cu"));

        let bottom_only_board = vec![
            BoardLayer::BlBCu,
            BoardLayer::BlBSilkS,
            BoardLayer::BlEdgeCuts,
        ];
        let top_err = default_visual_plot_layers(&bottom_only_board, PcbExportSide::TopOnly)
            .expect_err("top_only must fail closed when BL_F_Cu is disabled");
        assert!(top_err.to_string().contains("BL_F_Cu"));
    }
}
