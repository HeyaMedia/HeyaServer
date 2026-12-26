//! What a finished scan says about itself: one English line in `task_runs`,
//! and the numbers in it for a client with another language.

use std::fmt;

use schemars::JsonSchema;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, JsonSchema)]
pub(crate) struct ScanCounts {
    pub(super) files: i64,
    pub(super) awaiting: i64,
    /// Top folders that could not be settled and stayed as they were.
    pub(super) folders_left: i64,
    /// Files that were not found and were not marked missing.
    pub(super) missing_held: i64,
    /// Folders and files that could not be read.
    pub(super) unread: i64,
    /// Folders with media on the storage and none in the library.
    pub(super) absent_folders: i64,
}

const FILES: &str = "files observed";
const AWAITING: &str = "awaiting processing";
const FOLDERS_LEFT: &str = "folders left as they were";
const MISSING_HELD: &str = "files not found and not marked";
const UNREAD: &str = "folders or files could not be read";
const ABSENT: &str = "folders have media on the storage and none in the library";

impl fmt::Display for ScanCounts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {FILES}, {} {AWAITING}", self.files, self.awaiting)?;
        for (count, what) in [
            (self.folders_left, FOLDERS_LEFT),
            (self.missing_held, MISSING_HELD),
            (self.unread, UNREAD),
            (self.absent_folders, ABSENT),
        ] {
            if count > 0 {
                write!(f, ", {count} {what}")?;
            }
        }
        Ok(())
    }
}

impl ScanCounts {
    /// The numbers of a saved line. `None` for a line that a scan did not write.
    fn read(line: &str) -> Option<Self> {
        let mut counts = Self::default();
        for part in line.split(", ") {
            let (count, what) = part.split_once(' ')?;
            *match what {
                FILES => &mut counts.files,
                AWAITING => &mut counts.awaiting,
                FOLDERS_LEFT => &mut counts.folders_left,
                MISSING_HELD => &mut counts.missing_held,
                UNREAD => &mut counts.unread,
                ABSENT => &mut counts.absent_folders,
                _ => return None,
            } = count.parse().ok()?;
        }
        Some(counts)
    }
}

/// The numbers of a saved line, if it has some.
#[derive(Serialize, JsonSchema)]
#[serde(transparent)]
pub(crate) struct SummaryCounts(Option<ScanCounts>);

impl From<Option<String>> for SummaryCounts {
    fn from(line: Option<String>) -> Self {
        Self(line.as_deref().and_then(ScanCounts::read))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_line_gives_its_numbers_back() {
        let all = ScanCounts {
            files: 6,
            awaiting: 5,
            folders_left: 4,
            missing_held: 3,
            unread: 2,
            absent_folders: 1,
        };
        assert_eq!(ScanCounts::read(&all.to_string()), Some(all));
        let few = ScanCounts {
            files: 7,
            ..Default::default()
        };
        assert_eq!(few.to_string(), "7 files observed, 0 awaiting processing");
        assert_eq!(ScanCounts::read(&few.to_string()), Some(few));
        assert_eq!(ScanCounts::read("root_offline"), None);
    }
}
