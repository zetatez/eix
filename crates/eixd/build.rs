//! Build identity: `<version>+<sha>[-dirty] <date>`.
//!
//! The sha comes from the local git checkout and the date from the build
//! clock; nothing here touches the network. Crates without a checkout (a
//! source tarball) get `unknown` rather than a failing build.

fn main() {
    let sha = command("git", &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    let dirty = command("git", &["status", "--porcelain", "--untracked-files=no"])
        .map(|lines| if lines.is_empty() { "0" } else { "1" })
        .unwrap_or("0");
    let date = eix_build_date();
    for path in git_watch_paths() {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rustc-env=EIX_BUILD_SHA={sha}");
    println!("cargo:rustc-env=EIX_BUILD_DIRTY={dirty}");
    println!("cargo:rustc-env=EIX_BUILD_DATE={date}");
}

/// The files whose contents decide the sha, so a commit reruns this script.
///
/// `.git/HEAD` alone is not enough: on a normal checkout it is the constant
/// line `ref: refs/heads/<branch>`, and a commit rewrites the branch ref (or
/// `packed-refs` in a freshly cloned tree) instead. Cargo only reruns a build
/// script whose listed file changed, so the binary kept whatever sha it was
/// first built with.
fn git_watch_paths() -> Vec<String> {
    let mut paths: Vec<String> = ["HEAD", "packed-refs"]
        .into_iter()
        .filter_map(|name| command("git", &["rev-parse", "--git-path", name]))
        .collect();
    let loose = command("git", &["symbolic-ref", "-q", "HEAD"])
        .and_then(|branch| command("git", &["rev-parse", "--git-path", &branch]));
    if let Some(loose) = loose {
        // A branch that is still packed has no loose ref file yet. Watch the
        // directory it would appear in instead: creating the entry updates
        // that directory, and cargo reruns when a listed path is missing.
        let dir = std::path::Path::new(&loose)
            .parent()
            .map(|dir| dir.to_owned());
        let exists = std::path::Path::new(&loose).exists();
        paths.push(match (dir, exists) {
            (Some(dir), false) => dir.to_string_lossy().into_owned(),
            _ => loose,
        });
    }
    paths
}

fn command(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// UTC date as `YYYY-MM-DD`, without a date library.
fn eix_build_date() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

/// Howard Hinnant's days-to-civil conversion.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}
