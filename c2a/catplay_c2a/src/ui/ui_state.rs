use catplay_fb::{Anchor, AssetType, RenderOp, TextAlign, UiRect, Unit, resolve_rect};
use std::fmt::{Display, Formatter};

const ASSET_CAT: &[u8] = include_bytes!("../../assets/cat.jpg");
const ASSET_FONT_HEAD: &[u8] = include_bytes!("../../assets/VWHead-Regular.otf");
const ASSET_FONT_BOLD: &[u8] = include_bytes!("../../assets/VWHead-Bold.otf");
const ASSET_FONT_TEXT: &[u8] = include_bytes!("../../assets/VWText-Regular.ttf");

const CACHE_VERSION: &str = "ui-v2-vw-cat";

const BG_BLACK: u32 = 0x000000FF;
const CARD_BG: u32 = 0x13161CFF;
const CARD_BG_SELECTED: u32 = 0x1A212EFF;
const CARD_BORDER: u32 = 0x292E3AFF;
const CARD_BORDER_SELECTED: u32 = 0x5EA8FFFF;
const TEXT_PRIMARY: u32 = 0xF5F6F8FF;
const TEXT_SECONDARY: u32 = 0x8E96A4FF;
const TEXT_MUTED: u32 = 0x5A616EFF;
const ACCENT_BLUE: u32 = 0x5EA8FFFF;
const ACCENT_ONLINE: u32 = 0x34D399FF;
const DOT_ACTIVE: u32 = 0xF5F6F8FF;
const DOT_INACTIVE: u32 = 0x333844FF;

const FONT_HEAD: &str = "vw_head";
const FONT_BOLD: &str = "vw_bold";
const FONT_TEXT: &str = "vw_text";

const MAX_VISIBLE_PHONES: usize = 4;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PhoneOption {
    pub mac: String,
    pub name: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum UiState {
    Hidden,
    WaitingForConnection,
    Connecting { device: String, ticks: usize },
    Pairing { device: String, pin: String },
    SelectPhone { devices: Vec<PhoneOption>, selected: usize },
}

/// Computes the `UiRect` layout for each card on the `SelectPhone` screen.
/// Shared between rendering and touch hit-testing so tap targets match pixels exactly.
pub fn select_phone_card_ui_rects(count: usize) -> Vec<UiRect> {
    let n = count.min(MAX_VISIBLE_PHONES);
    if n == 0 {
        return Vec::new();
    }

    // Card height and vertical gap scale cleanly for 2, 3, or 4 phones in the 28%..84% band.
    let (card_h_pct, gap_pct) = match n {
        1 | 2 => (0.175_f32, 0.045_f32),
        3 => (0.145_f32, 0.032_f32),
        _ => (0.120_f32, 0.022_f32),
    };

    let total_h = n as f32 * card_h_pct + (n.saturating_sub(1)) as f32 * gap_pct;
    // Center vertically inside the body band [0.27, 0.87] -> center 0.57
    let start_y = 0.57_f32 - total_h * 0.5;

    (0..n)
        .map(|i| {
            let cy = start_y + i as f32 * (card_h_pct + gap_pct) + card_h_pct * 0.5;
            UiRect {
                x: Unit::Percent(0.5),
                y: Unit::Percent(cy),
                w: Unit::Percent(0.76),
                h: Unit::Percent(card_h_pct),
                anchor: Anchor::Center,
            }
        })
        .collect()
}

/// Returns the index of the phone card containing `(x, y)` in screen pixel coordinates, if any.
pub fn hit_test_phone_card(count: usize, x: u32, y: u32, width: u32, height: u32, dpi: f32) -> Option<usize> {
    let rects = select_phone_card_ui_rects(count);
    // Small touch forgiveness margin (8 px vertically) without overlapping neighbouring cards.
    for (idx, ui_rect) in rects.into_iter().enumerate() {
        let r = resolve_rect(ui_rect, width as i32, height as i32, dpi);
        let pad_x = 8u32;
        let pad_y = 6u32;
        let min_x = r.x.saturating_sub(pad_x);
        let max_x = r.x.saturating_add(r.w).saturating_add(pad_x);
        let min_y = r.y.saturating_sub(pad_y);
        let max_y = r.y.saturating_add(r.h).saturating_add(pad_y);
        if x >= min_x && x <= max_x && y >= min_y && y <= max_y {
            return Some(idx);
        }
    }
    None
}

fn format_pin(pin: &str) -> String {
    let digits: String = pin.chars().filter(|c| !c.is_whitespace()).collect();
    if digits.len() == 6 {
        format!("{} {}", &digits[..3], &digits[3..])
    } else {
        digits
    }
}

fn truncate_name(name: &str, max_chars: usize) -> String {
    let count = name.chars().count();
    if count <= max_chars {
        name.to_string()
    } else {
        let mut s: String = name.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn base_font_ops() -> Vec<RenderOp> {
    vec![
        RenderOp::LoadAssetConst {
            id: FONT_HEAD,
            buf: ASSET_FONT_HEAD,
            asset_type: AssetType::Font,
        },
        RenderOp::LoadAssetConst {
            id: FONT_BOLD,
            buf: ASSET_FONT_BOLD,
            asset_type: AssetType::Font,
        },
        RenderOp::LoadAssetConst {
            id: FONT_TEXT,
            buf: ASSET_FONT_TEXT,
            asset_type: AssetType::Font,
        },
    ]
}

fn release_font_ops() -> Vec<RenderOp> {
    vec![
        RenderOp::ReleaseFont { id: FONT_HEAD.into() },
        RenderOp::ReleaseFont { id: FONT_BOLD.into() },
        RenderOp::ReleaseFont { id: FONT_TEXT.into() },
    ]
}

impl UiState {
    pub fn cache_file_name(&self) -> Option<String> {
        match self {
            UiState::WaitingForConnection => Some("catplay_welcome.h264".to_string()),
            _ => None,
        }
    }

    pub fn cache_hash(&self) -> String {
        format!("{CACHE_VERSION}:{self}")
    }

    pub fn as_ops(&self) -> Vec<RenderOp> {
        match self {
            UiState::Hidden => vec![],

            UiState::WaitingForConnection => {
                let mut ops = base_font_ops();
                ops.push(RenderOp::LoadAssetConst {
                    id: "cat",
                    buf: ASSET_CAT,
                    asset_type: AssetType::Image,
                });
                ops.extend_from_slice(&[
                    RenderOp::SetBackground { rgba: BG_BLACK },
                    RenderOp::BlitAsset {
                        id: "cat".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.40),
                            w: Unit::Dp(350.0),
                            h: Unit::Dp(350.0),
                            anchor: Anchor::Center,
                        },
                    },
                    RenderOp::DrawText {
                        text: "Wireless CarPlay".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.70),
                            w: Unit::Percent(0.85),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineCenter,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_HEAD.into(),
                        font_size_pt: 25.0,
                        color: TEXT_PRIMARY,
                    },
                    RenderOp::DrawText {
                        text: "Ready to connect".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.81),
                            w: Unit::Percent(0.85),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineCenter,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_TEXT.into(),
                        font_size_pt: 13.5,
                        color: TEXT_SECONDARY,
                    },
                    RenderOp::ReleaseAsset { id: "cat".into() },
                ]);
                ops.extend(release_font_ops());
                ops
            }

            UiState::Connecting { device, ticks } => {
                let mut ops = base_font_ops();
                ops.push(RenderOp::LoadAssetConst {
                    id: "cat",
                    buf: ASSET_CAT,
                    asset_type: AssetType::Image,
                });
                let active_dot = ticks % 3;
                let device_label = truncate_name(device, 26);

                ops.extend_from_slice(&[
                    RenderOp::SetBackground { rgba: BG_BLACK },
                    RenderOp::BlitAsset {
                        id: "cat".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.39),
                            w: Unit::Dp(325.0),
                            h: Unit::Dp(325.0),
                            anchor: Anchor::Center,
                        },
                    },
                    RenderOp::DrawText {
                        text: format!("Connecting to {device_label}"),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.69),
                            w: Unit::Percent(0.88),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineCenter,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_HEAD.into(),
                        font_size_pt: 22.0,
                        color: TEXT_PRIMARY,
                    },
                    RenderOp::FillCircle {
                        cx: Unit::Percent(0.47),
                        cy: Unit::Percent(0.82),
                        radius_dp: if active_dot == 0 { 5.5 } else { 4.2 },
                        rgba: if active_dot == 0 { DOT_ACTIVE } else { DOT_INACTIVE },
                    },
                    RenderOp::FillCircle {
                        cx: Unit::Percent(0.50),
                        cy: Unit::Percent(0.82),
                        radius_dp: if active_dot == 1 { 5.5 } else { 4.2 },
                        rgba: if active_dot == 1 { DOT_ACTIVE } else { DOT_INACTIVE },
                    },
                    RenderOp::FillCircle {
                        cx: Unit::Percent(0.53),
                        cy: Unit::Percent(0.82),
                        radius_dp: if active_dot == 2 { 5.5 } else { 4.2 },
                        rgba: if active_dot == 2 { DOT_ACTIVE } else { DOT_INACTIVE },
                    },
                    RenderOp::ReleaseAsset { id: "cat".into() },
                ]);
                ops.extend(release_font_ops());
                ops
            }

            UiState::Pairing { device, pin } => {
                let mut ops = base_font_ops();
                let device_label = truncate_name(device, 28);
                let pin_label = format_pin(pin);

                ops.extend_from_slice(&[
                    RenderOp::SetBackground { rgba: BG_BLACK },
                    RenderOp::DrawText {
                        text: "BLUETOOTH PAIRING".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.13),
                            w: Unit::Percent(0.85),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineCenter,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_TEXT.into(),
                        font_size_pt: 12.0,
                        color: ACCENT_BLUE,
                    },
                    RenderOp::DrawText {
                        text: device_label,
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.22),
                            w: Unit::Percent(0.85),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineCenter,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_HEAD.into(),
                        font_size_pt: 23.0,
                        color: TEXT_PRIMARY,
                    },
                    // PIN card
                    RenderOp::FillRoundedRect {
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.52),
                            w: Unit::Percent(0.50),
                            h: Unit::Percent(0.25),
                            anchor: Anchor::Center,
                        },
                        radius_dp: 18.0,
                        rgba: CARD_BG,
                    },
                    RenderOp::StrokeRoundedRect {
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.52),
                            w: Unit::Percent(0.50),
                            h: Unit::Percent(0.25),
                            anchor: Anchor::Center,
                        },
                        radius_dp: 18.0,
                        thickness_dp: 1.8,
                        rgba: CARD_BORDER,
                    },
                    RenderOp::DrawText {
                        text: pin_label,
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.474),
                            w: Unit::Percent(0.46),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineCenter,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_BOLD.into(),
                        font_size_pt: 40.0,
                        color: TEXT_PRIMARY,
                    },
                    // Confirm button pill
                    RenderOp::FillRoundedRect {
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.81),
                            w: Unit::Percent(0.46),
                            h: Unit::Percent(0.125),
                            anchor: Anchor::Center,
                        },
                        radius_dp: 28.0,
                        rgba: CARD_BG_SELECTED,
                    },
                    RenderOp::StrokeRoundedRect {
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.81),
                            w: Unit::Percent(0.46),
                            h: Unit::Percent(0.125),
                            anchor: Anchor::Center,
                        },
                        radius_dp: 28.0,
                        thickness_dp: 1.8,
                        rgba: CARD_BORDER_SELECTED,
                    },
                    RenderOp::DrawText {
                        text: "Tap screen to pair".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.790),
                            w: Unit::Percent(0.44),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineCenter,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_HEAD.into(),
                        font_size_pt: 16.5,
                        color: TEXT_PRIMARY,
                    },
                ]);
                ops.extend(release_font_ops());
                ops
            }

            UiState::SelectPhone { devices, selected } => {
                let mut ops = base_font_ops();
                ops.push(RenderOp::SetBackground { rgba: BG_BLACK });

                // Header
                ops.push(RenderOp::DrawText {
                    text: "Select a Phone".into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.085),
                        w: Unit::Percent(0.85),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::BaselineCenter,
                    },
                    align: TextAlign::Center,
                    font_id: FONT_HEAD.into(),
                    font_size_pt: 23.0,
                    color: TEXT_PRIMARY,
                });
                ops.push(RenderOp::DrawText {
                    text: "Choose which device to launch CarPlay".into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.175),
                        w: Unit::Percent(0.85),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::BaselineCenter,
                    },
                    align: TextAlign::Center,
                    font_id: FONT_TEXT.into(),
                    font_size_pt: 12.5,
                    color: TEXT_SECONDARY,
                });

                let visible_count = devices.len().min(MAX_VISIBLE_PHONES);
                let card_rects = select_phone_card_ui_rects(visible_count);
                let selected_idx = if visible_count > 0 { (*selected).min(visible_count - 1) } else { 0 };
                let name_pt = match visible_count {
                    1 | 2 => 20.0,
                    3 => 18.0,
                    _ => 16.0,
                };

                for (idx, (dev, card_rect)) in devices.iter().take(visible_count).zip(card_rects).enumerate() {
                    let is_sel = idx == selected_idx;
                    let cy_pct = match card_rect.y {
                        Unit::Percent(p) => p,
                        _ => 0.5,
                    };

                    ops.push(RenderOp::FillRoundedRect {
                        rect: card_rect,
                        radius_dp: 14.0,
                        rgba: if is_sel { CARD_BG_SELECTED } else { CARD_BG },
                    });
                    ops.push(RenderOp::StrokeRoundedRect {
                        rect: card_rect,
                        radius_dp: 14.0,
                        thickness_dp: if is_sel { 2.2 } else { 1.4 },
                        rgba: if is_sel { CARD_BORDER_SELECTED } else { CARD_BORDER },
                    });

                    // Online status dot on the left inside the card
                    ops.push(RenderOp::FillCircle {
                        cx: Unit::Percent(0.165),
                        cy: Unit::Percent(cy_pct + 0.005),
                        radius_dp: 5.5,
                        rgba: ACCENT_ONLINE,
                    });

                    // Vertical optical centering for text (FontRenderer uses top-of-ascent as y)
                    let text_y_offset = match visible_count {
                        1 | 2 => 0.033,
                        3 => 0.030,
                        _ => 0.027,
                    };

                    // Device name (left-aligned)
                    ops.push(RenderOp::DrawText {
                        text: truncate_name(&dev.name, 26),
                        rect: UiRect {
                            x: Unit::Percent(0.205),
                            y: Unit::Percent(cy_pct - text_y_offset),
                            w: Unit::Percent(0.56),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineLeft,
                        },
                        align: TextAlign::Left,
                        font_id: if is_sel { FONT_BOLD.into() } else { FONT_HEAD.into() },
                        font_size_pt: name_pt,
                        color: TEXT_PRIMARY,
                    });

                    // Right chevron indicator
                    ops.push(RenderOp::DrawText {
                        text: ">".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.845),
                            y: Unit::Percent(cy_pct - text_y_offset),
                            w: Unit::Dp(0.0),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::BaselineRight,
                        },
                        align: TextAlign::Right,
                        font_id: FONT_HEAD.into(),
                        font_size_pt: name_pt,
                        color: if is_sel { ACCENT_BLUE } else { TEXT_MUTED },
                    });
                }

                // Subtle footer
                ops.push(RenderOp::DrawText {
                    text: "Wireless CarPlay".into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.905),
                        w: Unit::Percent(0.85),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::BaselineCenter,
                    },
                    align: TextAlign::Center,
                    font_id: FONT_TEXT.into(),
                    font_size_pt: 11.0,
                    color: TEXT_MUTED,
                });

                ops.extend(release_font_ops());
                ops
            }
        }
    }
}

impl Display for UiState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
