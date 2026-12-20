use diffstats::{diff_stats, FileStat};

fn stat(path: &str, added: u32, removed: u32) -> FileStat {
    FileStat {
        path: path.to_string(),
        added,
        removed,
    }
}

const MULTI: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 111..222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,3 +1,4 @@
 fn a() {}
-fn old() {}
+fn new() {}
+fn extra() {}
 \\ No newline at end of file
diff --git a/docs/b.md b/docs/b.md
--- a/docs/b.md
+++ b/docs/b.md
@@ -1 +1 @@
-hello
+world
";

#[test]
fn counts_per_file() {
    assert_eq!(
        diff_stats(MULTI),
        vec![stat("src/a.rs", 2, 1), stat("docs/b.md", 1, 1)]
    );
}

#[test]
fn skips_deleted_files() {
    let diff = "\
diff --git a/gone.txt b/gone.txt
--- a/gone.txt
+++ /dev/null
@@ -1,2 +0,0 @@
-one
-two
diff --git a/kept.txt b/kept.txt
--- /dev/null
+++ b/kept.txt
@@ -0,0 +1 @@
+only
";
    assert_eq!(diff_stats(diff), vec![stat("kept.txt", 1, 0)]);
}

#[test]
fn handles_edge_inputs() {
    assert!(diff_stats("").is_empty());
    assert!(diff_stats("no changes here\n").is_empty());
    let new_file = "\
--- /dev/null
+++ b/new.rs
@@ -0,0 +1,2 @@
+a
+b
";
    assert_eq!(diff_stats(new_file), vec![stat("new.rs", 2, 0)]);
}
