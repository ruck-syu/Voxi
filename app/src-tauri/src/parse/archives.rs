//! Zip and unzip (run with macOS `ditto`).

use super::{Pattern, RefusalReason, cap, checked_pat, pat, phrase::clean_name, src};
use crate::model::{ARCHIVE_EXTS, Intent};
use regex::Regex;
use std::sync::LazyLock;

/// "into a file called out.zip", "as an archive named out.zip" -> "out.zip"
static OUTPUT_LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:an?\s+)?(?:(?:zip\s+)?(?:file|archive)\s+)?(?:called|named)\s+").unwrap());

/// "into a zip", "as one archive": no name given, so Voxi picks one.
static NO_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(?:an?|one|1|a\s+single|single)\s+)?(?:zip|archive|zip\s+file|zipped\s+file|compressed\s+file)$").unwrap()
});
/// Target phrase naming an archive rather than a PDF merge output.
/// Bare "Archive" without an article stays eligible for PDF merges into a folder.
static ZIP_TARGET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:(?:(?:an?|one|1|a\s+single|single)\s+)?zip(?:\s+(?:archive|file))?|(?:an?|one|1|a\s+single|single)\s+archive)(?:\s+(?:called|named)\s+(.+))?$",
    )
    .unwrap()
});
/// "into one out.zip" -> "out.zip"
static COUNT_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:an?\s+single|single|one|1)\s+(\S+\.[a-z0-9]{1,5})$").unwrap());

pub(super) fn is_zip_target(text: &str) -> bool {
    ZIP_TARGET.is_match(text.trim())
}

fn output(raw: &str) -> Option<String> {
    let s = OUTPUT_LABEL.replace(raw.trim(), "");
    if NO_NAME.is_match(&s) {
        return None;
    }
    Some(clean_name(&COUNT_WORD.replace(&s, "$1")))
}

pub fn patterns() -> Vec<Pattern> {
    vec![
        pat("unzip", r#"^(?:unzip|decompress|expand|extract|unpack)\s+("[^"]+"|'[^']+'|.+?\.zip)(?:\s+(?:into|to|in)\s+(.+))?$"#, |c| {
            Some(Intent::Unzip { src: src(c, 1)?, destination: cap(c, 2).map(|s| clean_name(&s)) })
        }),
        pat(
            "make_zip",
            r#"^(?:(?:make|create|build|generate)\s+(?:an?\s+)?|create\s+1\s+)(?:single\s+)?(?:zip(?:\s+(?:archive|file))?|archive)\s+(?:from|of|out\s+of|with|using)\s+(.+?)(?:\s+(?:(?:into|as)\s+(.+)|(?:called|named)\s+((?:"[^"]+\.zip"|'[^']+\.zip'|\S+\.zip))))?$"#,
            |c| Some(Intent::Zip { src: src(c, 1)?, output: cap(c, 2).or_else(|| cap(c, 3)).and_then(|s| output(&s)) }),
        ),
        pat("turn_into_zip", r"^(turn|convert|combine|pack|bundle|put)\s+(.+?)(?:\s+together)?\s+(?:into|to)\s+(.+)$", |c| {
            let target = cap(c, 3)?;
            if c[1].eq_ignore_ascii_case("put") && target.eq_ignore_ascii_case("zip") {
                return None;
            }
            let captures = ZIP_TARGET.captures(&target)?;
            let output = captures.get(1).map(|name| clean_name(name.as_str()));
            Some(Intent::Zip { src: src(c, 2)?, output })
        }),
        checked_pat(
            "zip",
            r#"^(?:zip(?:\s+up)?|compress|archive)\s+(.+?)(?:\s+(?:(?:into|to|as)\s+(.+)|(?:called|named)\s+("[^"]+\.zip"|'[^']+\.zip'|\S+\.zip)))?$"#,
            |c| {
                let target = cap(c, 2).or_else(|| cap(c, 3));
                if target.as_deref().is_some_and(unsupported_format) {
                    return Some(Err(RefusalReason::UnsupportedAction));
                }
                Some(Ok(Intent::Zip { src: src(c, 1)?, output: target.and_then(|s| output(&s)) }))
            },
        ),
    ]
}

fn unsupported_format(raw: &str) -> bool {
    // A requested archive format is different from a filename stem, even
    // though Voxi can give a ZIP that stem when it is quoted explicitly.
    let word = raw.split_whitespace().find(|word| !["a", "an", "one", "1", "single"].iter().any(|a| word.eq_ignore_ascii_case(a)));
    word.is_some_and(|word| {
        let ext = word.rsplit_once('.').map_or(word, |(_, ext)| ext.trim_end_matches(['"', '\'']));
        !ext.eq_ignore_ascii_case("zip") && ARCHIVE_EXTS.iter().any(|format| ext.eq_ignore_ascii_case(format))
    })
}

#[cfg(test)]
mod tests {
    use crate::{
        model::{FileType, Filter, Intent, Source},
        parse::parse,
    };

    #[test]
    fn explicit_zip_outputs_do_not_merge_pdfs_or_move_items() {
        let expected = Intent::Zip {
            src: Source::set(None, Filter { file_type: Some(FileType::Pdfs), name_contains: Some("scan".into()), ..Default::default() }),
            output: Some("out.zip".into()),
        };
        for command in ["Put the \"scan\" PDFs together into a zip called out.zip", "put PDFs named scan together as out.zip"] {
            assert_eq!(parse(command).unwrap(), expected, "{command}");
        }
        assert_eq!(
            parse("put Project into a zip file named Project.zip").unwrap(),
            Intent::Zip { src: Source::item("Project"), output: Some("Project.zip".into()) }
        );
        assert!(matches!(parse("put PDFs together into combined.pdf"), Ok(Intent::MergePdf { .. })));
        assert!(matches!(parse("move report.pdf to \"Archive.zip\""), Ok(Intent::Move { .. })));
    }

    #[test]
    fn unsupported_compression_and_hidden_selection_preserve_literal_names() {
        for command in [
            "compress all the photos in Pictures to make them smaller",
            "compress photo.png without losing quality",
            "remove hidden files from Downloads",
            "list hidden folders in Documents",
        ] {
            assert!(parse(command).is_err(), "{command}");
        }
        assert!(matches!(parse("compress IMG_4421.heic"), Ok(Intent::Zip { .. })));
        assert_eq!(parse("zip \"to make them smaller\"").unwrap(), Intent::Zip { src: Source::item("to make them smaller"), output: None });
        assert!(parse("move \"hidden files\" to Documents").is_ok());
        assert!(parse("list files named hidden in Downloads").is_ok());
    }
}
