// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Xtreme Download Manager (XDM), Copyright (C) Subhra Das Gupta,
// GNU GPL with no version limit (used here under version 3, GPL-2.0 §9): XDMUtils.java,
// XDMApp.java, Config.java.
// Changed for Gravix: rewritten in Rust, 2027.

//! Categories by file extension (XDM's `XDMUtils.findCategory`) and the folder
//! for each (`XDMApp.getFolder`, `Config.getCategory*`).
//!
//! Changed from XDM: the last extension is compared exactly (XDM's "rpm" entry
//! had no dot and matched any name ending in those letters), and these were
//! added: flac, m4a (music); m4v (videos); dmg, iso, pkg (programs); tar, xz,
//! zst (compressed).

use std::path::{Path, PathBuf};

use crate::model::{Category, CategoryFolders};

const DOCUMENTS: &[&str] = &[
    "doc", "docx", "txt", "pdf", "rtf", "xml", "c", "cpp", "java", "cs", "vb", "html", "htm", "chm", "xls",
    "xlsx", "ppt", "pptx", "js", "css",
];
const COMPRESSED: &[&str] = &[
    "7z", "zip", "rar", "gz", "tgz", "tbz2", "bz2", "lzh", "sit", "z", "tar", "xz", "zst",
];
const MUSIC: &[&str] = &[
    "mp3", "wma", "ogg", "aiff", "au", "mid", "midi", "mp2", "mpa", "wav", "aac", "oga", "ogx", "ogm", "spx",
    "opus", "flac", "m4a",
];
const PROGRAMS: &[&str] = &[
    "exe", "msi", "bin", "sh", "deb", "cab", "cpio", "dll", "jar", "rpm", "run", "py", "dmg", "iso", "pkg",
];
const VIDEOS: &[&str] = &[
    "mpg", "mpeg", "avi", "flv", "asf", "mov", "mpe", "wmv", "mkv", "mp4", "3gp", "divx", "vob", "webm",
    "ts", "m4v",
];

/// The category of a file name, from its last extension, case ignored.
pub(crate) fn category_of(name: &str) -> Category {
    let Some(ext) = Path::new(name).extension() else {
        return Category::Other;
    };
    let ext = ext.to_string_lossy().to_lowercase();
    let lists = [
        (DOCUMENTS, Category::Documents),
        (COMPRESSED, Category::Compressed),
        (MUSIC, Category::Music),
        (PROGRAMS, Category::Programs),
        (VIDEOS, Category::Videos),
    ];
    lists
        .into_iter()
        .find(|(list, _)| list.contains(&ext.as_str()))
        .map_or(Category::Other, |(_, category)| category)
}

impl CategoryFolders {
    /// The folder for `category`: its own, else `<base>/<Category>`, where
    /// `other` is `base` itself.
    pub(crate) fn folder(&self, category: Category, base: &Path) -> PathBuf {
        let (own, default_name) = match category {
            Category::Documents => (&self.documents, Some("Documents")),
            Category::Compressed => (&self.compressed, Some("Compressed")),
            Category::Music => (&self.music, Some("Music")),
            Category::Programs => (&self.programs, Some("Programs")),
            Category::Videos => (&self.videos, Some("Videos")),
            Category::Other => (&self.other, None),
        };
        match (
            own.as_deref().map(str::trim).filter(|f| !f.is_empty()),
            default_name,
        ) {
            (Some(own), _) => PathBuf::from(own),
            (None, Some(name)) => base.join(name),
            (None, None) => base.to_path_buf(),
        }
    }

    /// Every folder that is set, for validation.
    pub(crate) fn set(&self) -> impl Iterator<Item = &str> {
        [
            &self.documents,
            &self.compressed,
            &self.music,
            &self.programs,
            &self.videos,
            &self.other,
        ]
        .into_iter()
        .filter_map(|f| f.as_deref().map(str::trim).filter(|f| !f.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// Every extension of every list, so dropping one fails a case.
    #[test]
    fn every_listed_extension_has_its_category() {
        for (list, category) in [
            (DOCUMENTS, Category::Documents),
            (COMPRESSED, Category::Compressed),
            (MUSIC, Category::Music),
            (PROGRAMS, Category::Programs),
            (VIDEOS, Category::Videos),
        ] {
            for ext in list {
                assert_eq!(category_of(&format!("file.{ext}")), category, "{ext}");
            }
        }
    }

    #[rstest]
    #[case::upper_case("SETUP.DMG", Category::Programs)]
    #[case::mixed_case("Song.Mp3", Category::Music)]
    #[case::last_extension("backup.tar.gz", Category::Compressed)]
    #[case::inner_extension_only("movie.mp4.part", Category::Other)]
    #[case::no_extension("README", Category::Other)]
    #[case::dotfile(".zip", Category::Other)]
    #[case::unknown("data.xyz", Category::Other)]
    #[case::ends_in_letters_only("corpm", Category::Other)]
    #[case::xdm_rpm_typo("archive.xrpm", Category::Other)]
    #[case::rpm("tool.rpm", Category::Programs)]
    fn category_of_a_name(#[case] name: &str, #[case] expected: Category) {
        assert_eq!(category_of(name), expected);
    }

    #[rstest]
    #[case(Category::Documents, "/base/Documents")]
    #[case(Category::Compressed, "/base/Compressed")]
    #[case(Category::Music, "/base/Music")]
    #[case(Category::Programs, "/base/Programs")]
    #[case(Category::Videos, "/base/Videos")]
    #[case(Category::Other, "/base")]
    fn unset_folder_is_under_the_base(#[case] category: Category, #[case] expected: &str) {
        assert_eq!(
            CategoryFolders::default().folder(category, Path::new("/base")),
            PathBuf::from(expected)
        );
    }

    /// Each category its own folder, so a swapped arm fails a case.
    #[rstest]
    #[case(Category::Documents, "/d")]
    #[case(Category::Compressed, "/c")]
    #[case(Category::Music, "/m")]
    #[case(Category::Programs, "/p")]
    #[case(Category::Videos, "/v")]
    #[case(Category::Other, "/o")]
    fn own_folder_is_used(#[case] category: Category, #[case] expected: &str) {
        let own = |f: &str| Some(format!(" {f} "));
        let folders = CategoryFolders {
            documents: own("/d"),
            compressed: own("/c"),
            music: own("/m"),
            programs: own("/p"),
            videos: own("/v"),
            other: own("/o"),
        };

        assert_eq!(
            (
                folders.folder(category, Path::new("/base")),
                folders.set().count()
            ),
            (PathBuf::from(expected), 6)
        );
    }

    #[test]
    fn blank_folder_counts_as_unset() {
        let folders = CategoryFolders {
            music: Some("  ".into()),
            ..CategoryFolders::default()
        };

        assert_eq!(
            (
                folders.folder(Category::Music, Path::new("/base")),
                folders.set().count()
            ),
            (PathBuf::from("/base/Music"), 0)
        );
    }
}
