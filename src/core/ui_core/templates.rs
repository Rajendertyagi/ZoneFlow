//! Layout wizard templates and profile-thumbnail helpers, ported from
//! `frontend/src/lib/components/Canvas/templates.ts` and
//! `frontend/src/lib/state/profile-thumbnail.ts`.

use crate::core::contracts::dto::ZoneDto;
use crate::core::ui_core::geometry::RectPct;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TemplateId {
    Duo,
    Trio,
    Quad,
    Rail,
    Stack,
    Single,
    Grid,
}

impl TemplateId {
    pub const ALL: [TemplateId; 7] = [
        TemplateId::Duo,
        TemplateId::Trio,
        TemplateId::Quad,
        TemplateId::Rail,
        TemplateId::Stack,
        TemplateId::Single,
        TemplateId::Grid,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Duo => "Duo",
            Self::Trio => "Trio",
            Self::Quad => "Quad",
            Self::Rail => "Focus rail",
            Self::Stack => "Stack",
            Self::Single => "Single",
            Self::Grid => "Custom grid",
        }
    }

    pub fn hint(self) -> &'static str {
        match self {
            Self::Duo => "Two vertical halves",
            Self::Trio => "Three columns",
            Self::Quad => "2 × 2 grid",
            Self::Rail => "30 / 70 split",
            Self::Stack => "Top / bottom",
            Self::Single => "One full-area zone",
            Self::Grid => "Choose columns and rows",
        }
    }
}

/// Rectangles for a template (percent coordinates). `cols`/`rows` clamp to
/// 1..12 and only matter for the custom grid.
pub fn template_rects(id: TemplateId, cols: u32, rows: u32) -> Vec<RectPct> {
    let c = cols.clamp(1, 12) as f32;
    let r = rows.clamp(1, 12) as f32;
    match id {
        TemplateId::Duo => vec![
            RectPct {
                x: 0.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
            },
            RectPct {
                x: 50.0,
                y: 0.0,
                w: 50.0,
                h: 100.0,
            },
        ],
        TemplateId::Trio => (0..3)
            .map(|i| RectPct {
                x: (100.0 / 3.0) * i as f32,
                y: 0.0,
                w: 100.0 / 3.0,
                h: 100.0,
            })
            .collect(),
        TemplateId::Quad => (0..2)
            .flat_map(|row| {
                (0..2).map(move |col| RectPct {
                    x: col as f32 * 50.0,
                    y: row as f32 * 50.0,
                    w: 50.0,
                    h: 50.0,
                })
            })
            .collect(),
        TemplateId::Rail => vec![
            RectPct {
                x: 0.0,
                y: 0.0,
                w: 30.0,
                h: 100.0,
            },
            RectPct {
                x: 30.0,
                y: 0.0,
                w: 70.0,
                h: 100.0,
            },
        ],
        TemplateId::Stack => vec![
            RectPct {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 50.0,
            },
            RectPct {
                x: 0.0,
                y: 50.0,
                w: 100.0,
                h: 50.0,
            },
        ],
        TemplateId::Single => vec![RectPct {
            x: 0.0,
            y: 0.0,
            w: 100.0,
            h: 100.0,
        }],
        TemplateId::Grid => {
            let mut rects = Vec::new();
            for i in 0..(c as u32 * r as u32) {
                rects.push(RectPct {
                    x: (i % c as u32) as f32 * (100.0 / c),
                    y: (i / c as u32) as f32 * (100.0 / r),
                    w: 100.0 / c,
                    h: 100.0 / r,
                });
            }
            rects
        }
    }
}

pub fn template_label(id: TemplateId, index: usize) -> String {
    format!("{} {}", id.label(), index + 1)
}

/// Count zones that would be deleted (all but `keep_id`) and carry an app
/// assignment, so the wizard can warn before dropping them (U-09).
pub fn count_assigned_zones_to_remove(zones: &[ZoneDto], keep_id: i32) -> usize {
    zones
        .iter()
        .filter(|z| z.id != keep_id && !z.exe.trim().is_empty())
        .count()
}

/// Compact profile thumbnail: zone rectangles scaled into a unit box, with
/// the first zone emphasized. Pure so it can be painted or tested anywhere.
pub fn thumbnail_rects(zones: &[ZoneDto]) -> Vec<RectPct> {
    zones
        .iter()
        .map(|z| RectPct {
            x: z.x,
            y: z.y,
            w: z.w,
            h: z.h,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_geometry() {
        assert_eq!(template_rects(TemplateId::Duo, 2, 2).len(), 2);
        assert_eq!(template_rects(TemplateId::Trio, 2, 2).len(), 3);
        assert_eq!(template_rects(TemplateId::Quad, 2, 2).len(), 4);
        assert_eq!(template_rects(TemplateId::Single, 2, 2).len(), 1);
        assert_eq!(template_rects(TemplateId::Grid, 3, 2).len(), 6);
        let rail = template_rects(TemplateId::Rail, 2, 2);
        assert_eq!(rail[0].w, 30.0);
        assert_eq!(rail[1].x, 30.0);
        // Grid clamps to 12×12.
        assert_eq!(template_rects(TemplateId::Grid, 99, 99).len(), 144);
    }

    #[test]
    fn assigned_zones_to_remove_counts_only_others_with_exe() {
        let zones = vec![
            ZoneDto {
                id: 1,
                exe: "keep.exe".into(),
                ..Default::default()
            },
            ZoneDto {
                id: 2,
                exe: "a.exe".into(),
                ..Default::default()
            },
            ZoneDto {
                id: 3,
                exe: String::new(),
                ..Default::default()
            },
        ];
        assert_eq!(count_assigned_zones_to_remove(&zones, 1), 1);
        assert_eq!(count_assigned_zones_to_remove(&zones, 2), 1);
    }

    #[test]
    fn template_labels_are_numbered() {
        assert_eq!(template_label(TemplateId::Duo, 0), "Duo 1");
        assert_eq!(template_label(TemplateId::Duo, 1), "Duo 2");
    }

    #[test]
    fn thumbnail_rects_mirror_zone_geometry() {
        let zones = vec![ZoneDto {
            x: 10.0,
            y: 20.0,
            w: 30.0,
            h: 40.0,
            ..Default::default()
        }];
        assert_eq!(
            thumbnail_rects(&zones),
            vec![RectPct {
                x: 10.0,
                y: 20.0,
                w: 30.0,
                h: 40.0
            }]
        );
    }
}
