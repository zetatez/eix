/// Per-file line counts for a unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    pub path: String,
    pub added: u32,
    pub removed: u32,
}

/// Summarise a unified diff, one entry per file in order of appearance.
pub fn diff_stats(diff: &str) -> Vec<FileStat> {
    let mut stats: Vec<FileStat> = Vec::new();
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            stats.push(FileStat {
                path: path.to_string(),
                added: 0,
                removed: 0,
            });
        } else if line.starts_with('+') {
            if let Some(stat) = stats.last_mut() {
                stat.added += 1;
            }
        } else if line.starts_with('-') {
            if let Some(stat) = stats.last_mut() {
                stat.removed += 1;
            }
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_FILE: &str = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1 +1,2 @@
 one
+two
";

    #[test]
    fn strips_patch_prefix() {
        assert_eq!(
            diff_stats(ONE_FILE),
            vec![FileStat {
                path: "a.txt".to_string(),
                added: 1,
                removed: 0,
            }]
        );
    }

    #[test]
    fn ignores_headers_and_hunks() {
        assert_eq!(
            diff_stats(ONE_FILE)[0].removed,
            0,
            "the --- header must not count as a removal"
        );
    }
}
