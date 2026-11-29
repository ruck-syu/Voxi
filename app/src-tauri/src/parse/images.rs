//! Image conversion and resizing (run with macOS `sips`).

use super::{Pattern, cap, pat, typed_src};
use crate::model::{FileType, ImageFormat, Intent};

pub fn patterns() -> Vec<Pattern> {
    vec![
        pat(
            "convert_image",
            r"^(?:convert|change|turn|save|make)\s+(.+?)\s+(?:(?:to|into|as|in)\s+)?(?:a\s+)?(png|jpe?g|webp|heic)(?:s|\s+files?|\s+format|\s+images?)?$",
            |c| {
                let format = match cap(c, 2)?.to_ascii_lowercase().as_str() {
                    "png" => ImageFormat::Png,
                    "jpg" | "jpeg" => ImageFormat::Jpg,
                    "webp" => ImageFormat::Webp,
                    _ => ImageFormat::Heic,
                };
                Some(Intent::ConvertImage { src: typed_src(c, 1, FileType::Images)?, format })
            },
        ),
        pat(
            "resize_image",
            r"^(?:re\s*size|scale(?:\s+down)?|shrink)\s+(.+?)\s+(?:(?:down\s+)?to\s+(\d+)\s*(?:px|pixels?)?|(\d+)\s*(?:px|pixels?))(?:\s+(?:wide|width|across|in\s+width))?$",
            |c| {
                let width: u32 = cap(c, 2).or_else(|| cap(c, 3))?.parse().ok().filter(|w| *w > 0)?;
                Some(Intent::ResizeImage { src: typed_src(c, 1, FileType::Images)?, width })
            },
        ),
        pat("make_image_wide", r"^make\s+(.+?)\s+(\d+)\s*(?:px|pixels?)\s+wide$", |c| {
            let width = cap(c, 2)?.parse().ok().filter(|w| *w > 0)?;
            Some(Intent::ResizeImage { src: typed_src(c, 1, FileType::Images)?, width })
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Source, parse::parse};

    #[test]
    fn make_wide_requires_a_positive_pixel_width() {
        for width in ["1200px", "1200 pixel", "1200 pixels"] {
            assert_eq!(
                parse(&format!("Make photo.jpg {width} wide")).unwrap(),
                Intent::ResizeImage { src: Source::item("photo.jpg"), width: 1200 }
            );
        }
        for width in ["0px", "1200", "4294967296px", "50 percent"] {
            assert!(parse(&format!("Make photo.jpg {width} wide")).is_err(), "{width}");
        }
    }
}
