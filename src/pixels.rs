//! Decoded images: 8-bit gray or RGB samples.

/// An image of `width * height` pixels with `channels` samples each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pixels {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// 1 (gray) or 3 (RGB).
    pub(crate) channels: u8,
    pub(crate) samples: Vec<u8>,
}

impl Pixels {
    /// `None` if there are not exactly as many samples as needed, or if the
    /// image is neither gray nor RGB.
    pub(crate) fn new(width: u32, height: u32, channels: u8, samples: Vec<u8>) -> Option<Pixels> {
        let need = (u64::from(width) * u64::from(height)).checked_mul(channels.into());
        (matches!(channels, 1 | 3) && Some(samples.len() as u64) == need).then_some(Pixels {
            width,
            height,
            channels,
            samples,
        })
    }

    pub(crate) fn is_gray(&self) -> bool {
        self.channels == 1
    }

    /// The red, green and blue of a pixel of an RGB image.
    pub(crate) fn rgb(&self, x: u32, y: u32) -> [u8; 3] {
        let at = (y as usize * self.width as usize + x as usize) * 3;
        [self.samples[at], self.samples[at + 1], self.samples[at + 2]]
    }

    /// The luminance of an RGB image (ITU-R BT.709).
    pub(crate) fn to_gray(&self) -> Pixels {
        let luma = |&[r, g, b]: &[u8; 3]| {
            ((2126 * u32::from(r) + 7152 * u32::from(g) + 722 * u32::from(b)) / 10000) as u8
        };
        Pixels {
            width: self.width,
            height: self.height,
            channels: 1,
            samples: self.samples.as_chunks().0.iter().map(luma).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_have_to_fit() {
        assert!(Pixels::new(2, 3, 1, vec![0; 6]).is_some());
        assert!(Pixels::new(2, 3, 3, vec![0; 18]).is_some());
        assert!(Pixels::new(2, 3, 3, vec![0; 17]).is_none());
        assert!(Pixels::new(2, 3, 1, vec![0; 7]).is_none());
        assert!(Pixels::new(2, 3, 4, vec![0; 24]).is_none());
        assert!(Pixels::new(u32::MAX, u32::MAX, 3, vec![]).is_none());
    }

    #[test]
    fn pixels_are_found_and_turned_gray() {
        let samples = vec![
            255, 0, 0, 0, 255, 0, //
            0, 0, 255, 255, 255, 255, //
            0, 0, 0, 90, 90, 90,
        ];
        let image = Pixels::new(2, 3, 3, samples).unwrap();
        assert_eq!(image.rgb(1, 0), [0, 255, 0]);
        assert_eq!(image.rgb(0, 1), [0, 0, 255]);
        assert_eq!(image.rgb(1, 2), [90; 3]);
        let gray = image.to_gray();
        assert_eq!((gray.width, gray.height, gray.channels), (2, 3, 1));
        assert_eq!(gray.samples, [54, 182, 18, 255, 0, 90]);
    }
}
