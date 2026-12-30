use std::collections::HashMap;

use catplay_carplay::msg::{CommandHidSendReport, HidDevice};
use log::debug;

/// Semantic UI input event decoded from a head unit's CarPlay HID report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidUiEvent {
    TouchDown { x: u32, y: u32 },
    TouchUp { x: u32, y: u32 },
    DialDelta(i8),
    SelectPress,
    AnyButton,
}

#[derive(Debug, Clone, Copy)]
struct BitField {
    bit_offset: usize,
    bit_size: usize,
    logical_min: i32,
    logical_max: i32,
    signed: bool,
}

impl BitField {
    fn extract_unsigned(&self, data: &[u8]) -> Option<u32> {
        if self.bit_size == 0 || self.bit_size > 32 {
            return None;
        }
        let end_byte = (self.bit_offset + self.bit_size).div_ceil(8);
        if end_byte > data.len() {
            return None;
        }
        let mut val: u32 = 0;
        for i in 0..self.bit_size {
            let bit_idx = self.bit_offset + i;
            let byte = data[bit_idx / 8];
            let bit = (byte >> (bit_idx % 8)) & 1;
            val |= (bit as u32) << i;
        }
        Some(val)
    }

    fn extract_signed(&self, data: &[u8]) -> Option<i32> {
        let raw = self.extract_unsigned(data)?;
        if self.signed && self.bit_size < 32 {
            let sign_bit = 1u32 << (self.bit_size - 1);
            if raw & sign_bit != 0 {
                let mask = !((1u32 << self.bit_size) - 1);
                return Some((raw | mask) as i32);
            }
        }
        Some(raw as i32)
    }
}

#[derive(Debug, Clone)]
struct TouchParser {
    report_id: Option<u8>,
    touch_bit: BitField,
    x: BitField,
    y: BitField,
    was_touching: bool,
    last_x: u32,
    last_y: u32,
}

#[derive(Debug, Clone)]
struct KnobParser {
    report_id: Option<u8>,
    select_bit: Option<BitField>,
    wheel: Option<BitField>,
    was_select_pressed: bool,
}

#[derive(Debug, Clone)]
enum ParsedHidDevice {
    Touch(TouchParser),
    Knob(KnobParser),
}

/// Decodes raw `CommandHidSendReport` payloads using the HID report descriptors
/// announced by the car head unit in `/info`.
pub struct HidInputDecoder {
    screen_w: u32,
    screen_h: u32,
    devices: HashMap<String, ParsedHidDevice>,
}

impl HidInputDecoder {
    pub fn from_hid_devices(hid_devices: &[HidDevice], screen_w: u32, screen_h: u32) -> Self {
        let mut devices = HashMap::new();
        for dev in hid_devices {
            if let Some(parsed) = parse_hid_descriptor(dev.hid_descriptor.as_ref()) {
                debug!("Registered HID UI device '{}' ({}) -> {:?}", dev.name, dev.uuid, parsed);
                devices.insert(dev.uuid.clone(), parsed);
            }
        }
        Self {
            screen_w,
            screen_h,
            devices,
        }
    }

    pub fn decode(&mut self, report: &CommandHidSendReport) -> Option<HidUiEvent> {
        let raw = report.hid_report.as_ref();
        let Some(device) = self.devices.get_mut(&report.uuid) else {
            return (!raw.is_empty()).then_some(HidUiEvent::AnyButton);
        };

        match device {
            ParsedHidDevice::Touch(t) => {
                let payload = match t.report_id {
                    Some(id) => {
                        if raw.first().copied() != Some(id) {
                            return None;
                        }
                        &raw[1..]
                    }
                    None => raw,
                };

                let touching = t.touch_bit.extract_unsigned(payload)? != 0;
                let rx = t.x.extract_signed(payload)?;
                let ry = t.y.extract_signed(payload)?;
                let x = scale_axis(rx, t.x.logical_min, t.x.logical_max, self.screen_w);
                let y = scale_axis(ry, t.y.logical_min, t.y.logical_max, self.screen_h);

                if touching {
                    t.was_touching = true;
                    t.last_x = x;
                    t.last_y = y;
                    Some(HidUiEvent::TouchDown { x, y })
                } else if t.was_touching {
                    t.was_touching = false;
                    // Some head units zero X/Y on release; fall back to last_x/last_y if both are 0.
                    let (ux, uy) = if x == 0 && y == 0 {
                        (t.last_x, t.last_y)
                    } else {
                        (x, y)
                    };
                    Some(HidUiEvent::TouchUp { x: ux, y: uy })
                } else {
                    None
                }
            }
            ParsedHidDevice::Knob(k) => {
                let payload = match k.report_id {
                    Some(id) => {
                        if raw.first().copied() != Some(id) {
                            return None;
                        }
                        &raw[1..]
                    }
                    None => raw,
                };

                if let Some(wheel) = k.wheel {
                    if let Some(delta) = wheel.extract_signed(payload) {
                        if delta != 0 {
                            return Some(HidUiEvent::DialDelta(delta.clamp(-127, 127) as i8));
                        }
                    }
                }
                if let Some(sel) = k.select_bit {
                    let pressed = sel.extract_unsigned(payload).unwrap_or(0) != 0;
                    if pressed && !k.was_select_pressed {
                        k.was_select_pressed = true;
                        return Some(HidUiEvent::SelectPress);
                    } else if !pressed {
                        k.was_select_pressed = false;
                    }
                }
                None
            }
        }
    }
}

fn scale_axis(val: i32, min: i32, max: i32, target: u32) -> u32 {
    if target == 0 || max <= min {
        return 0;
    }
    let clamped = val.clamp(min, max) - min;
    let span = (max - min) as u64;
    let scaled = (clamped as u64 * target as u64) / span;
    scaled.min(target.saturating_sub(1) as u64) as u32
}

/// Minimal USB HID Report Descriptor parser covering CarPlay touchscreens and rotary knobs.
fn parse_hid_descriptor(desc: &[u8]) -> Option<ParsedHidDevice> {
    let mut i = 0usize;
    let mut usage_page: u32 = 0;
    let mut logical_min: i32 = 0;
    let mut logical_max: i32 = 0;
    let mut report_size: usize = 0;
    let mut report_count: usize = 0;
    let mut report_id: Option<u8> = None;
    let mut local_usages: Vec<u32> = Vec::new();
    let mut bit_offset: usize = 0;

    let mut is_digitizer_app = false;
    let mut touch_bit: Option<BitField> = None;
    let mut touch_x: Option<BitField> = None;
    let mut touch_y: Option<BitField> = None;
    let mut touch_report_id: Option<u8> = None;

    let mut knob_select: Option<BitField> = None;
    let mut knob_wheel: Option<BitField> = None;
    let mut knob_report_id: Option<u8> = None;

    while i < desc.len() {
        let prefix = desc[i];
        i += 1;

        if prefix == 0xFE {
            // Long item: skip
            if i >= desc.len() {
                break;
            }
            let data_len = desc[i] as usize;
            i = (i + 2 + data_len).min(desc.len());
            continue;
        }

        let size_code = prefix & 0x03;
        let data_len = match size_code {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if i + data_len > desc.len() {
            break;
        }

        let item_type = (prefix >> 2) & 0x03; // 0=Main, 1=Global, 2=Local
        let item_tag = (prefix >> 4) & 0x0F;

        let uval = read_u32_le(&desc[i..i + data_len]);
        let sval = read_i32_le(&desc[i..i + data_len]);
        i += data_len;

        match (item_type, item_tag) {
            // Global items
            (1, 0x0) => usage_page = uval,
            (1, 0x1) => logical_min = sval,
            (1, 0x2) => logical_max = sval,
            (1, 0x7) => report_size = uval as usize,
            (1, 0x8) => {
                report_id = Some(uval as u8);
                bit_offset = 0;
            }
            (1, 0x9) => report_count = uval as usize,

            // Local items
            (2, 0x0) => local_usages.push(uval),

            // Main items
            (0, 0xA) => {
                // Collection
                if uval == 0x01 && usage_page == 0x0D {
                    // Digitizers Application Collection
                    is_digitizer_app = true;
                }
                local_usages.clear();
            }
            (0, 0xC) => {
                // End Collection
                local_usages.clear();
            }
            (0, 0x8) => {
                // Input
                let is_const = (uval & 0x01) != 0;
                if !is_const && report_size > 0 && report_count > 0 {
                    for idx in 0..report_count {
                        let usage = local_usages
                            .get(idx)
                            .or_else(|| local_usages.last())
                            .copied()
                            .unwrap_or(0);
                        let field = BitField {
                            bit_offset: bit_offset + idx * report_size,
                            bit_size: report_size,
                            logical_min,
                            logical_max,
                            signed: logical_min < 0,
                        };

                        if is_digitizer_app {
                            // Touch (0x33) or Tip Switch (0x42) on Digitizers page (0x0D)
                            if usage_page == 0x0D && (usage == 0x33 || usage == 0x42) && touch_bit.is_none() {
                                touch_bit = Some(field);
                                touch_report_id = report_id;
                            } else if usage_page == 0x01 && usage == 0x30 && touch_x.is_none() {
                                touch_x = Some(field);
                            } else if usage_page == 0x01 && usage == 0x31 && touch_y.is_none() {
                                touch_y = Some(field);
                            }
                        } else {
                            // Button 1 (Select) on Button page (0x09) or Menu Pick (0x41) on Consumer page (0x0C)
                            if ((usage_page == 0x09 && usage == 0x01) || (usage_page == 0x0C && usage == 0x41))
                                && knob_select.is_none()
                            {
                                knob_select = Some(field);
                                knob_report_id = report_id;
                            }
                            // Wheel (0x38) on Generic Desktop (0x01)
                            if usage_page == 0x01 && usage == 0x38 && knob_wheel.is_none() {
                                knob_wheel = Some(field);
                                knob_report_id = report_id;
                            }
                        }
                    }
                }
                bit_offset += report_size * report_count;
                local_usages.clear();
            }
            (0, 0x9) | (0, 0xB) => {
                // Output / Feature
                local_usages.clear();
            }
            _ => {}
        }
    }

    if let (Some(touch_bit), Some(x), Some(y)) = (touch_bit, touch_x, touch_y) {
        return Some(ParsedHidDevice::Touch(TouchParser {
            report_id: touch_report_id,
            touch_bit,
            x,
            y,
            was_touching: false,
            last_x: 0,
            last_y: 0,
        }));
    }

    if knob_select.is_some() || knob_wheel.is_some() {
        return Some(ParsedHidDevice::Knob(KnobParser {
            report_id: knob_report_id,
            select_bit: knob_select,
            wheel: knob_wheel,
            was_select_pressed: false,
        }));
    }

    None
}

fn read_u32_le(bytes: &[u8]) -> u32 {
    match bytes.len() {
        0 => 0,
        1 => bytes[0] as u32,
        2 => u16::from_le_bytes([bytes[0], bytes[1]]) as u32,
        4 => u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        _ => 0,
    }
}

fn read_i32_le(bytes: &[u8]) -> i32 {
    match bytes.len() {
        0 => 0,
        1 => bytes[0] as i8 as i32,
        2 => i16::from_le_bytes([bytes[0], bytes[1]]) as i32,
        4 => i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exact 62-byte Touch Screen descriptor captured from 2018 VW Polo Delphi MIB2
    const POLO_TOUCH_DESC: &[u8] = &[
        0x05, 0x0d, 0x09, 0x04, 0xa1, 0x01, 0x05, 0x0d, 0x09, 0x22, 0xa1, 0x02, 0x05, 0x0d, 0x09, 0x33,
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x01,
        0x05, 0x01, 0x09, 0x30, 0x15, 0x00, 0x26, 0x20, 0x03, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, 0x09,
        0x31, 0x15, 0x00, 0x26, 0xe0, 0x01, 0x75, 0x10, 0x95, 0x01, 0x81, 0x02, 0xc0, 0xc0,
    ];

    // Exact 63-byte Knobs descriptor captured from 2018 VW Polo Delphi MIB2
    const POLO_KNOBS_DESC: &[u8] = &[
        0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x05, 0x0c, 0x0a, 0xb5, 0x00, 0x0a, 0xb6, 0x00, 0x75, 0x01,
        0x95, 0x02, 0x81, 0x02, 0x05, 0x09, 0x09, 0x01, 0x75, 0x01, 0x95, 0x01, 0x81, 0x02, 0x05, 0x0c,
        0x09, 0xb3, 0x09, 0xb4, 0x75, 0x01, 0x95, 0x02, 0x81, 0x02, 0x75, 0x01, 0x95, 0x03, 0x81, 0x03,
        0x05, 0x01, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7f, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, 0xc0,
    ];

    #[test]
    fn decodes_vw_polo_touch_and_knobs() {
        let devices = vec![
            HidDevice {
                name: "Touch Screen".into(),
                uuid: "touch-uuid".into(),
                hid_descriptor: POLO_TOUCH_DESC.to_vec().into(),
                ..Default::default()
            },
            HidDevice {
                name: "Knobs".into(),
                uuid: "knobs-uuid".into(),
                hid_descriptor: POLO_KNOBS_DESC.to_vec().into(),
                ..Default::default()
            },
        ];

        let mut decoder = HidInputDecoder::from_hid_devices(&devices, 800, 480);

        // Touch down at (400, 240)
        let ev = decoder.decode(&CommandHidSendReport {
            uuid: "touch-uuid".into(),
            hid_report: vec![0x01, 0x90, 0x01, 0xF0, 0x00].into(),
            timestamp: None,
        });
        assert_eq!(ev, Some(HidUiEvent::TouchDown { x: 400, y: 240 }));

        // Touch up at (400, 240)
        let ev = decoder.decode(&CommandHidSendReport {
            uuid: "touch-uuid".into(),
            hid_report: vec![0x00, 0x90, 0x01, 0xF0, 0x00].into(),
            timestamp: None,
        });
        assert_eq!(ev, Some(HidUiEvent::TouchUp { x: 400, y: 240 }));

        // Knob turn +1
        let ev = decoder.decode(&CommandHidSendReport {
            uuid: "knobs-uuid".into(),
            hid_report: vec![0x00, 0x01].into(),
            timestamp: None,
        });
        assert_eq!(ev, Some(HidUiEvent::DialDelta(1)));

        // Knob turn -1
        let ev = decoder.decode(&CommandHidSendReport {
            uuid: "knobs-uuid".into(),
            hid_report: vec![0x00, 0xFF].into(),
            timestamp: None,
        });
        assert_eq!(ev, Some(HidUiEvent::DialDelta(-1)));

        // Knob select press (bit 2 of byte 0)
        let ev = decoder.decode(&CommandHidSendReport {
            uuid: "knobs-uuid".into(),
            hid_report: vec![0x04, 0x00].into(),
            timestamp: None,
        });
        assert_eq!(ev, Some(HidUiEvent::SelectPress));
    }
}
