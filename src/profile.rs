//! Whether gray colors in an RGB color space look the same in DeviceGray.
//!
//! Readers show DeviceRGB and DeviceGray with about the tone curve of sRGB.
//! A profile with another one (that of old Macs, say) makes the same numbers
//! lighter or darker, so an image must not lose it.

use crate::limits::inflate;
use crate::model::{Document, Object};
use crate::{dict_int, resolve};

/// How far tones may be from those of sRGB, of 255.
const TOLERANCE: f64 = 2.0;
/// Real RGB profiles have some hundred bytes to a few kilobytes, those with
/// large tables a few megabytes. Those have no simple curves.
const MAX_PROFILE: usize = 1 << 20;

/// Whether the default color spaces that any resources of the document set
/// leave the gray colors of DeviceRGB and DeviceGray alike.
pub(crate) fn defaults_are_plain(doc: &Document) -> bool {
    let mut todo: Vec<&Object> = doc.objects.values().collect();
    while let Some(object) = todo.pop() {
        let dict = match object {
            Object::Array(items) => {
                todo.extend(items);
                continue;
            }
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &stream.dict,
            _ => continue,
        };
        if dict.has(b"DefaultGray")
            || dict
                .get(b"DefaultRGB")
                .is_ok_and(|space| !is_plain(doc, space, true))
        {
            return false;
        }
        todo.extend(dict.iter().map(|(_, value)| value));
    }
    true
}

/// Whether gray colors in the RGB color space `space`, or in the one an
/// Indexed space has its colors in, look the same in DeviceGray.
pub(crate) fn is_plain(doc: &Document, space: &Object, defaults_are_plain: bool) -> bool {
    let is_device = |space: &Object| matches!(space, Object::Name(name) if name == b"DeviceRGB");
    let mut space = resolve(doc, space);
    if let Ok(Object::Array(parts)) = space
        && let [Object::Name(family), base, _, _] = &parts[..]
        && family == b"Indexed"
    {
        space = resolve(doc, base);
    }
    match space {
        Ok(Object::Array(parts)) => match &parts[..] {
            [device] => is_device(device) && defaults_are_plain,
            [Object::Name(family), profile] if family == b"ICCBased" => {
                let Ok(Object::Stream(profile)) = resolve(doc, profile) else {
                    return false;
                };
                dict_int(&profile.dict, b"N") == Some(3)
                    && inflate(profile, MAX_PROFILE)
                        .is_ok_and(|data| has_srgb_tones(&data) == Some(true))
            }
            _ => false,
        },
        Ok(space) => is_device(space) && defaults_are_plain,
        Err(_) => false,
    }
}

/// Whether the ICC profile `data` has the tone curve of sRGB for all three
/// colors. None if it is damaged.
fn has_srgb_tones(data: &[u8]) -> Option<bool> {
    let word = |at: usize| {
        let bytes = data.get(at..at.checked_add(4)?)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    };
    if data.get(16..20)? != b"RGB " || data.get(20..24)? != b"XYZ " {
        return Some(false);
    }
    let mut curves = 0;
    for i in 0..word(128)?.min(200) as usize {
        let entry = 132 + 12 * i;
        match data.get(entry..entry + 4)? {
            // Tables count before the curves.
            b"A2B0" | b"A2B1" | b"A2B2" | b"D2B0" | b"D2B1" | b"D2B2" | b"D2B3" => {
                return Some(false);
            }
            b"rTRC" | b"gTRC" | b"bTRC" => {
                let curve = data.get(word(entry + 4)? as usize..)?;
                for step in 0..=32 {
                    let value = f64::from(step) / 32.0;
                    let shown = srgb_encode(tone(curve, value)?);
                    let off = (shown - value).abs() * 255.0;
                    if off.is_nan() || off > TOLERANCE {
                        return Some(false);
                    }
                }
                curves += 1;
            }
            _ => {}
        }
    }
    Some(curves == 3)
}

/// The light that a curve of a profile gives for `value`.
fn tone(curve: &[u8], value: f64) -> Option<f64> {
    let count = u32::from_be_bytes(curve.get(8..12)?.try_into().ok()?) as usize;
    match curve.get(..4)? {
        b"curv" => {
            let entry = |i: usize| {
                let at = i.checked_mul(2)?.checked_add(12)?;
                let bytes = curve.get(at..at.checked_add(2)?)?;
                Some(f64::from(u16::from_be_bytes(bytes.try_into().ok()?)))
            };
            match count {
                0 => Some(value),
                1 => Some(value.powf(entry(0)? / 256.0)),
                _ => {
                    let place = value * (count - 1) as f64;
                    let before = entry(place as usize)?;
                    let after = entry((place as usize + 1).min(count - 1))?;
                    Some((before + (after - before) * place.fract()) / 65535.0)
                }
            }
        }
        b"para" => {
            let parameter = |i: usize| {
                let bytes = curve.get(12 + 4 * i..16 + 4 * i)?;
                Some(f64::from(i32::from_be_bytes(bytes.try_into().ok()?)) / 65536.0)
            };
            // Y = (aX + b)^g + e from d on, and cX + f below.
            let g = parameter(0)?;
            let (a, b, c, d, e, f) = match count >> 16 {
                0 => return Some(value.powf(g)),
                kind @ (1 | 2) => {
                    let (a, b) = (parameter(1)?, parameter(2)?);
                    let e = if kind == 2 { parameter(3)? } else { 0.0 };
                    (a, b, 0.0, -b / a, e, e)
                }
                kind @ (3 | 4) => {
                    let (e, f) = match kind {
                        3 => (0.0, 0.0),
                        _ => (parameter(5)?, parameter(6)?),
                    };
                    let [a, b, c, d] = [1, 2, 3, 4].map(parameter);
                    (a?, b?, c?, d?, e, f)
                }
                _ => return None,
            };
            Some(if value >= d {
                (a * value + b).powf(g) + e
            } else {
                c * value + f
            })
        }
        _ => None,
    }
}

fn srgb_encode(light: f64) -> f64 {
    if light <= 0.003_130_8 {
        light * 12.92
    } else {
        1.055 * light.powf(1.0 / 2.4) - 0.055
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Dictionary, Stream, dictionary};

    /// A profile with this curve for all three colors.
    fn profile(curve: &[u8]) -> Vec<u8> {
        let mut data = vec![0; 128];
        data[16..24].copy_from_slice(b"RGB XYZ ");
        data.extend(3u32.to_be_bytes());
        for tag in [b"rTRC", b"gTRC", b"bTRC"] {
            data.extend(tag);
            data.extend(168u32.to_be_bytes());
            data.extend((curve.len() as u32).to_be_bytes());
        }
        data.extend(curve);
        data
    }

    fn table(values: &[u16]) -> Vec<u8> {
        let mut curve = b"curv\0\0\0\0".to_vec();
        curve.extend((values.len() as u32).to_be_bytes());
        curve.extend(values.iter().flat_map(|value| value.to_be_bytes()));
        curve
    }

    fn formula(kind: u16, parameters: &[f64]) -> Vec<u8> {
        let mut curve = b"para\0\0\0\0".to_vec();
        curve.extend(kind.to_be_bytes());
        curve.extend([0, 0]);
        for parameter in parameters {
            curve.extend(((parameter * 65536.0).round() as i32).to_be_bytes());
        }
        curve
    }

    /// As IEC 61966-2-1 has it.
    fn srgb_decode(value: f64) -> f64 {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }

    #[test]
    fn only_the_tones_of_srgb_are_those_of_gray() {
        let sampled = |f: fn(f64) -> f64| -> Vec<u16> {
            let value = |i| f(f64::from(i) / 1023.0) * 65535.0;
            (0..1024).map(|i| value(i).round() as u16).collect()
        };
        let srgb = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045];
        let with_offsets = [&srgb[..], &[0.0, 0.0]].concat();
        let cases = [
            (table(&sampled(srgb_decode)), Some(true)),
            (formula(3, &srgb), Some(true)),
            (formula(4, &with_offsets), Some(true)),
            // Linear, and powers: 1.8 is that of old Macs.
            (table(&[]), Some(false)),
            (table(&[0, 65535]), Some(false)),
            (table(&[461]), Some(false)),
            (table(&sampled(|v| v.powf(1.8))), Some(false)),
            (formula(0, &[1.8]), Some(false)),
            (formula(1, &[2.4, 1.0, 0.0]), Some(false)),
            (formula(2, &[2.4, 1.0, 0.0, 0.1]), Some(false)),
            (formula(1, &[2.4, 0.0, 0.0]), Some(false)),
            // Powers of negative numbers.
            (formula(3, &[2.4, -1.0, 0.0, 0.0, 0.0]), Some(false)),
            // Damaged.
            (formula(3, &srgb[..4]), None),
            (formula(5, &srgb), None),
            (table(&sampled(srgb_decode))[..900].to_vec(), None),
            (b"curv".to_vec(), None),
            (b"abcd\0\0\0\0\0\0\0\0".to_vec(), None),
        ];
        for (i, (curve, expected)) in cases.iter().enumerate() {
            assert_eq!(has_srgb_tones(&profile(curve)), *expected, "{i}");
        }
        assert_eq!(tone(&table(&[0, 65535]), 0.75), Some(0.75));
        assert_eq!(tone(&formula(2, &[1.0, 1.0, 0.0, 0.25]), 0.5), Some(0.75));
        let good = profile(&formula(3, &srgb));
        let change = |at: usize, to: &[u8]| {
            let mut data = good.clone();
            data[at..at + to.len()].copy_from_slice(to);
            has_srgb_tones(&data)
        };
        assert_eq!(change(16, b"GRAY"), Some(false));
        assert_eq!(change(20, b"Lab "), Some(false));
        // A table in place of a curve, a curve missing, one elsewhere.
        assert_eq!(change(132, b"A2B0"), Some(false));
        assert_eq!(change(144, b"abcd"), Some(false));
        assert_eq!(change(160, &[0xff; 4]), None);
        assert_eq!(change(128, &[0xff; 4]), None);
        assert_eq!(has_srgb_tones(b""), None);
    }

    #[test]
    fn color_spaces_are_looked_into() {
        let mut doc = Document::new();
        let mut add = |curve: Vec<u8>| {
            let stream = Stream::new(dictionary! { "N" => 3 }, profile(&curve));
            let profile = doc.add_object(stream);
            Object::Array(vec!["ICCBased".into(), profile.into()])
        };
        let srgb = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045];
        let (plain, other) = (add(formula(3, &srgb)), add(table(&[461])));
        let indexed = |base: &Object| {
            let table = Object::string_literal(vec![0; 3]);
            Object::Array(vec!["Indexed".into(), base.clone(), 0.into(), table])
        };
        let device = Object::from("DeviceRGB");
        let alone = Object::Array(vec![device.clone()]);
        for (space, expected) in [(&plain, true), (&other, false)] {
            assert_eq!(is_plain(&doc, space, false), expected);
            assert_eq!(is_plain(&doc, &indexed(space), false), expected);
        }
        for space in [&device, &alone, &indexed(&device)] {
            assert!(is_plain(&doc, space, true));
            assert!(!is_plain(&doc, space, false));
        }
        let calibrated = Object::Array(vec!["CalRGB".into(), Dictionary::new().into()]);
        assert!(!is_plain(&doc, &calibrated, true));
        assert!(!is_plain(&doc, &Object::Null, true));

        // The defaults of resources, wherever they are.
        assert!(defaults_are_plain(&doc));
        let mut with = |key: &str, space: &Object| {
            let spaces = dictionary! { key => space.clone() };
            let resources = dictionary! { "ColorSpace" => spaces };
            let form = dictionary! { "Resources" => resources.clone() };
            let form = doc.add_object(Stream::new(form, vec![]));
            let found = defaults_are_plain(&doc);
            doc.objects.remove(&form);
            let array = doc.add_object(vec![resources.into()]);
            assert_eq!(defaults_are_plain(&doc), found);
            doc.objects.remove(&array);
            found
        };
        assert!(with("DefaultRGB", &plain));
        assert!(with("DefaultRGB", &device));
        assert!(!with("DefaultRGB", &other));
        assert!(!with("DefaultGray", &plain));
    }
}
