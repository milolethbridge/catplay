use catplay_fb::{Anchor, AssetType, RenderOp, TextAlign, UiRect, Unit, resolve_rect};
use std::fmt::{Display, Formatter};

const ASSET_LOGO: &[u8] = include_bytes!("../../assets/carplay_logo.png");
const ASSET_FONT_HEAD: &[u8] = include_bytes!("../../assets/VWHead-Regular.otf");
const ASSET_FONT_BOLD: &[u8] = include_bytes!("../../assets/VWHead-Bold.otf");
const ASSET_FONT_TEXT: &[u8] = include_bytes!("../../assets/VWText-Regular.ttf");

const CACHE_VERSION: &str = "ui-v3-vw-carplay";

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
pub struct SwitchPhoneOption {
    pub mac: String,
    pub name: String,
    pub active: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SwitchPhoneHit {
    Card(usize),
    BackToCarPlay,
    VwMenu,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum UiState {
    Hidden,
    WaitingForConnection,
    Connecting { device: String, ticks: usize },
    Pairing { device: String, pin: String },
    SelectPhone { devices: Vec<PhoneOption>, selected: usize },
    SwitchPhone { devices: Vec<SwitchPhoneOption>, selected: usize },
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

/// Computes the `UiRect` layout for each phone card on the in-session `SwitchPhone` screen.
/// Leaves room at the bottom for the "Back to CarPlay" and "VW Menu" action pills.
pub fn switch_phone_card_ui_rects(count: usize) -> Vec<UiRect> {
    let n = count.min(MAX_VISIBLE_PHONES);
    if n == 0 {
        return Vec::new();
    }

    let (card_h_pct, gap_pct) = match n {
        1 => (0.175_f32, 0.0_f32),
        2 => (0.165_f32, 0.042_f32),
        3 => (0.135_f32, 0.028_f32),
        _ => (0.112_f32, 0.020_f32),
    };

    let total_h = n as f32 * card_h_pct + (n.saturating_sub(1)) as f32 * gap_pct;
    // Center vertically inside the middle band [0.22, 0.77] -> center 0.495
    let start_y = 0.495_f32 - total_h * 0.5;

    (0..n)
        .map(|i| {
            let cy = start_y + i as f32 * (card_h_pct + gap_pct) + card_h_pct * 0.5;
            UiRect {
                x: Unit::Percent(0.5),
                y: Unit::Percent(cy),
                w: Unit::Percent(0.78),
                h: Unit::Percent(card_h_pct),
                anchor: Anchor::Center,
            }
        })
        .collect()
}

/// Returns `(back_to_carplay_rect, vw_menu_rect)` for the bottom action bar on `SwitchPhone`.
pub fn switch_phone_action_rects() -> (UiRect, UiRect) {
    let back = UiRect {
        x: Unit::Percent(0.305),
        y: Unit::Percent(0.875),
        w: Unit::Percent(0.375),
        h: Unit::Percent(0.118),
        anchor: Anchor::Center,
    };
    let vw_menu = UiRect {
        x: Unit::Percent(0.695),
        y: Unit::Percent(0.875),
        w: Unit::Percent(0.375),
        h: Unit::Percent(0.118),
        anchor: Anchor::Center,
    };
    (back, vw_menu)
}

/// Hit-tests `(x, y)` in screen pixel coordinates against cards and bottom action pills on `SwitchPhone`.
pub fn hit_test_switch_phone(count: usize, x: u32, y: u32, width: u32, height: u32, dpi: f32) -> Option<SwitchPhoneHit> {
    for (idx, ui_rect) in switch_phone_card_ui_rects(count).into_iter().enumerate() {
        let r = resolve_rect(ui_rect, width as i32, height as i32, dpi);
        let pad_x = 8u32;
        let pad_y = 5u32;
        if x >= r.x.saturating_sub(pad_x)
            && x <= r.x.saturating_add(r.w).saturating_add(pad_x)
            && y >= r.y.saturating_sub(pad_y)
            && y <= r.y.saturating_add(r.h).saturating_add(pad_y)
        {
            return Some(SwitchPhoneHit::Card(idx));
        }
    }

    let (back_rect, vw_rect) = switch_phone_action_rects();
    for (ui_rect, hit) in [(back_rect, SwitchPhoneHit::BackToCarPlay), (vw_rect, SwitchPhoneHit::VwMenu)] {
        let r = resolve_rect(ui_rect, width as i32, height as i32, dpi);
        let pad_x = 6u32;
        let pad_y = 8u32;
        if x >= r.x.saturating_sub(pad_x)
            && x <= r.x.saturating_add(r.w).saturating_add(pad_x)
            && y >= r.y.saturating_sub(pad_y)
            && y <= r.y.saturating_add(r.h).saturating_add(pad_y)
        {
            return Some(hit);
        }
    }

    None
}

/// Returns the `UiRect` for the "Cancel" pill button on the `Connecting` screen.
pub fn connecting_cancel_rect() -> UiRect {
    UiRect {
        x: Unit::Percent(0.5),
        y: Unit::Percent(0.845),
        w: Unit::Percent(0.32),
        h: Unit::Percent(0.125),
        anchor: Anchor::Center,
    }
}

/// Returns `true` if `(x, y)` in screen pixel coordinates hits the "Cancel" pill on `Connecting`.
pub fn hit_test_connecting_cancel(x: u32, y: u32, width: u32, height: u32, dpi: f32) -> bool {
    let r = resolve_rect(connecting_cancel_rect(), width as i32, height as i32, dpi);
    let pad_x = 12u32;
    let pad_y = 12u32;
    x >= r.x.saturating_sub(pad_x)
        && x <= r.x.saturating_add(r.w).saturating_add(pad_x)
        && y >= r.y.saturating_sub(pad_y)
        && y <= r.y.saturating_add(r.h).saturating_add(pad_y)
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
                    id: "logo",
                    buf: ASSET_LOGO,
                    asset_type: AssetType::Image,
                });
                ops.extend_from_slice(&[
                    RenderOp::SetBackground { rgba: BG_BLACK },
                    RenderOp::BlitAsset {
                        id: "logo".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.36),
                            w: Unit::Dp(178.0),
                            h: Unit::Dp(178.0),
                            anchor: Anchor::Center,
                        },
                    },
                    RenderOp::DrawText {
                        text: "Wireless CarPlay".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.65),
                            w: Unit::Percent(0.85),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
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
                            y: Unit::Percent(0.76),
                            w: Unit::Percent(0.85),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_TEXT.into(),
                        font_size_pt: 13.5,
                        color: TEXT_SECONDARY,
                    },
                    RenderOp::ReleaseAsset { id: "logo".into() },
                ]);
                ops.extend(release_font_ops());
                ops
            }

            UiState::Connecting { device, ticks } => {
                let mut ops = base_font_ops();
                ops.push(RenderOp::LoadAssetConst {
                    id: "logo",
                    buf: ASSET_LOGO,
                    asset_type: AssetType::Image,
                });
                let active_dot = ticks % 3;
                let device_label = truncate_name(device, 26);
                let cancel_rect = connecting_cancel_rect();

                ops.extend_from_slice(&[
                    RenderOp::SetBackground { rgba: BG_BLACK },
                    RenderOp::BlitAsset {
                        id: "logo".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.29),
                            w: Unit::Dp(148.0),
                            h: Unit::Dp(148.0),
                            anchor: Anchor::Center,
                        },
                    },
                    RenderOp::DrawText {
                        text: format!("Connecting to {device_label}"),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.55),
                            w: Unit::Percent(0.88),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_HEAD.into(),
                        font_size_pt: 22.0,
                        color: TEXT_PRIMARY,
                    },
                    RenderOp::FillCircle {
                        cx: Unit::Percent(0.47),
                        cy: Unit::Percent(0.67),
                        radius_dp: if active_dot == 0 { 5.5 } else { 4.2 },
                        rgba: if active_dot == 0 { DOT_ACTIVE } else { DOT_INACTIVE },
                    },
                    RenderOp::FillCircle {
                        cx: Unit::Percent(0.50),
                        cy: Unit::Percent(0.67),
                        radius_dp: if active_dot == 1 { 5.5 } else { 4.2 },
                        rgba: if active_dot == 1 { DOT_ACTIVE } else { DOT_INACTIVE },
                    },
                    RenderOp::FillCircle {
                        cx: Unit::Percent(0.53),
                        cy: Unit::Percent(0.67),
                        radius_dp: if active_dot == 2 { 5.5 } else { 4.2 },
                        rgba: if active_dot == 2 { DOT_ACTIVE } else { DOT_INACTIVE },
                    },
                    RenderOp::FillRoundedRect {
                        rect: cancel_rect,
                        radius_dp: 24.0,
                        rgba: CARD_BG,
                    },
                    RenderOp::StrokeRoundedRect {
                        rect: cancel_rect,
                        radius_dp: 24.0,
                        thickness_dp: 1.5,
                        rgba: CARD_BORDER,
                    },
                    RenderOp::DrawText {
                        text: "Cancel".into(),
                        rect: UiRect {
                            x: cancel_rect.x,
                            y: cancel_rect.y,
                            w: cancel_rect.w,
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_HEAD.into(),
                        font_size_pt: 15.0,
                        color: TEXT_PRIMARY,
                    },
                    RenderOp::ReleaseAsset { id: "logo".into() },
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
                            y: Unit::Percent(0.14),
                            w: Unit::Percent(0.85),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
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
                            y: Unit::Percent(0.24),
                            w: Unit::Percent(0.85),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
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
                            y: Unit::Percent(0.52),
                            w: Unit::Percent(0.46),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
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
                            y: Unit::Percent(0.81),
                            w: Unit::Percent(0.44),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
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
                        y: Unit::Percent(0.115),
                        w: Unit::Percent(0.85),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::Center,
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
                        y: Unit::Percent(0.195),
                        w: Unit::Percent(0.85),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::Center,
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
                        cy: Unit::Percent(cy_pct),
                        radius_dp: 5.5,
                        rgba: ACCENT_ONLINE,
                    });

                    // Device name (left-aligned, vertically centered on card)
                    ops.push(RenderOp::DrawText {
                        text: truncate_name(&dev.name, 26),
                        rect: UiRect {
                            x: Unit::Percent(0.205),
                            y: Unit::Percent(cy_pct),
                            w: Unit::Percent(0.56),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::CenterLeft,
                        },
                        align: TextAlign::Left,
                        font_id: if is_sel { FONT_BOLD.into() } else { FONT_HEAD.into() },
                        font_size_pt: name_pt,
                        color: TEXT_PRIMARY,
                    });

                    // Right chevron indicator (vertically centered on card)
                    ops.push(RenderOp::DrawText {
                        text: ">".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.845),
                            y: Unit::Percent(cy_pct),
                            w: Unit::Dp(0.0),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::CenterRight,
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
                        y: Unit::Percent(0.925),
                        w: Unit::Percent(0.85),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::Center,
                    },
                    align: TextAlign::Center,
                    font_id: FONT_TEXT.into(),
                    font_size_pt: 11.0,
                    color: TEXT_MUTED,
                });

                ops.extend(release_font_ops());
                ops
            }

            UiState::SwitchPhone { devices, selected } => {
                let mut ops = base_font_ops();
                ops.push(RenderOp::SetBackground { rgba: BG_BLACK });

                // Header
                ops.push(RenderOp::DrawText {
                    text: "Switch Phone".into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.095),
                        w: Unit::Percent(0.85),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::Center,
                    },
                    align: TextAlign::Center,
                    font_id: FONT_HEAD.into(),
                    font_size_pt: 22.0,
                    color: TEXT_PRIMARY,
                });

                let visible_count = devices.len().min(MAX_VISIBLE_PHONES);
                let subtitle = if visible_count <= 1 {
                    "Pair another phone via Bluetooth: Wireless CarPlay"
                } else {
                    "Tap a phone to switch, or return to CarPlay"
                };
                ops.push(RenderOp::DrawText {
                    text: subtitle.into(),
                    rect: UiRect {
                        x: Unit::Percent(0.5),
                        y: Unit::Percent(0.172),
                        w: Unit::Percent(0.88),
                        h: Unit::Dp(0.0),
                        anchor: Anchor::Center,
                    },
                    align: TextAlign::Center,
                    font_id: FONT_TEXT.into(),
                    font_size_pt: 11.5,
                    color: TEXT_SECONDARY,
                });

                let card_rects = switch_phone_card_ui_rects(visible_count);
                let total_focus = visible_count + 2;
                let selected_idx = (*selected).min(total_focus.saturating_sub(1));
                let name_pt = match visible_count {
                    1 | 2 => 19.0,
                    3 => 17.0,
                    _ => 15.5,
                };

                if visible_count == 0 {
                    ops.push(RenderOp::DrawText {
                        text: "No paired phones found".into(),
                        rect: UiRect {
                            x: Unit::Percent(0.5),
                            y: Unit::Percent(0.495),
                            w: Unit::Percent(0.8),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
                        },
                        align: TextAlign::Center,
                        font_id: FONT_HEAD.into(),
                        font_size_pt: 17.0,
                        color: TEXT_SECONDARY,
                    });
                }

                for (idx, (dev, card_rect)) in devices.iter().take(visible_count).zip(card_rects).enumerate() {
                    let is_sel = idx == selected_idx;
                    let cy_pct = match card_rect.y {
                        Unit::Percent(p) => p,
                        _ => 0.5,
                    };

                    ops.push(RenderOp::FillRoundedRect {
                        rect: card_rect,
                        radius_dp: 13.0,
                        rgba: if is_sel { CARD_BG_SELECTED } else { CARD_BG },
                    });
                    ops.push(RenderOp::StrokeRoundedRect {
                        rect: card_rect,
                        radius_dp: 13.0,
                        thickness_dp: if is_sel { 2.2 } else { 1.4 },
                        rgba: if is_sel { CARD_BORDER_SELECTED } else { CARD_BORDER },
                    });

                    let dot_color = if dev.active {
                        ACCENT_ONLINE
                    } else if is_sel {
                        ACCENT_BLUE
                    } else {
                        TEXT_MUTED
                    };
                    ops.push(RenderOp::FillCircle {
                        cx: Unit::Percent(0.155),
                        cy: Unit::Percent(cy_pct),
                        radius_dp: 5.5,
                        rgba: dot_color,
                    });

                    ops.push(RenderOp::DrawText {
                        text: truncate_name(&dev.name, 22),
                        rect: UiRect {
                            x: Unit::Percent(0.195),
                            y: Unit::Percent(cy_pct),
                            w: Unit::Percent(0.50),
                            h: Unit::Dp(0.0),
                            anchor: Anchor::CenterLeft,
                        },
                        align: TextAlign::Left,
                        font_id: if is_sel { FONT_BOLD.into() } else { FONT_HEAD.into() },
                        font_size_pt: name_pt,
                        color: TEXT_PRIMARY,
                    });

                    if dev.active {
                        ops.push(RenderOp::DrawText {
                            text: "Connected".into(),
                            rect: UiRect {
                                x: Unit::Percent(0.855),
                                y: Unit::Percent(cy_pct),
                                w: Unit::Dp(0.0),
                                h: Unit::Dp(0.0),
                                anchor: Anchor::CenterRight,
                            },
                            align: TextAlign::Right,
                            font_id: FONT_TEXT.into(),
                            font_size_pt: 12.5,
                            color: ACCENT_ONLINE,
                        });
                    } else {
                        ops.push(RenderOp::DrawText {
                            text: ">".into(),
                            rect: UiRect {
                                x: Unit::Percent(0.855),
                                y: Unit::Percent(cy_pct),
                                w: Unit::Dp(0.0),
                                h: Unit::Dp(0.0),
                                anchor: Anchor::CenterRight,
                            },
                            align: TextAlign::Right,
                            font_id: FONT_HEAD.into(),
                            font_size_pt: name_pt,
                            color: if is_sel { ACCENT_BLUE } else { TEXT_MUTED },
                        });
                    }
                }

                // Bottom action pills: Back to CarPlay | VW Menu
                let (back_rect, vw_rect) = switch_phone_action_rects();
                let back_sel = selected_idx == visible_count;
                let vw_sel = selected_idx == visible_count + 1;

                for (rect, label, is_sel) in [
                    (back_rect, "Back to CarPlay", back_sel),
                    (vw_rect, "VW Menu", vw_sel),
                ] {
                    ops.push(RenderOp::FillRoundedRect {
                        rect,
                        radius_dp: 24.0,
                        rgba: if is_sel { CARD_BG_SELECTED } else { CARD_BG },
                    });
                    ops.push(RenderOp::StrokeRoundedRect {
                        rect,
                        radius_dp: 24.0,
                        thickness_dp: if is_sel { 2.0 } else { 1.4 },
                        rgba: if is_sel { CARD_BORDER_SELECTED } else { CARD_BORDER },
                    });
                    ops.push(RenderOp::DrawText {
                        text: label.into(),
                        rect: UiRect {
                            x: rect.x,
                            y: rect.y,
                            w: rect.w,
                            h: Unit::Dp(0.0),
                            anchor: Anchor::Center,
                        },
                        align: TextAlign::Center,
                        font_id: if is_sel { FONT_BOLD.into() } else { FONT_HEAD.into() },
                        font_size_pt: 14.5,
                        color: TEXT_PRIMARY,
                    });
                }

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
