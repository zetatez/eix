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
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rustc-env=EIX_BUILD_SHA={sha}");
    println!("cargo:rustc-env=EIX_BUILD_DIRTY={dirty}");
    println!("cargo:rustc-env=EIX_BUILD_DATE={date}");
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
