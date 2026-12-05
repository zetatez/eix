//! Android entry point for the all-Rust eix client.
//!
//! On Android the process is started by `android.app.NativeActivity`, which
//! loads `libeix_android.so` and calls [`android_main`]. eframe owns the window,
//! so the body only builds `NativeOptions` with the activity handle and hands
//! the app from [`crate::ui::create_app`] to `eframe::run_native`.
//!
//! There is no Java or Kotlin source in the APK: `android-activity` is the
//! `native-activity` backend, and the manifest points `android.app.lib_name` at
//! `eix_android`.

mod math;
mod media;
mod remote;
mod ui;

/// Start the window from the activity Android created.
///
/// `eframe` reads `android_app` from `NativeOptions` to attach its winit event
/// loop to the existing `ANativeActivity`; without it a native-activity build
/// panics on the first frame.
#[cfg(target_os = "android")]
#[no_mangle]
pub fn android_main(app: android_activity::AndroidApp) {
    // Both settings files live in this app's private directory, which only the
    // activity can name. Doing it before `run_native` means the first frame
    // already uses the saved text size and server list instead of flashing the
    // defaults.
    let private_dir = app.internal_data_path();
    ui::set_preferences_dir(private_dir.clone());
    ui::set_profiles_dir(private_dir);
    let options = eframe::NativeOptions {
        android_app: Some(app),
        ..Default::default()
    };
    if let Err(err) = eframe::run_native("eix", options, Box::new(|cc| Ok(ui::create_app(cc)))) {
        eprintln!("cannot start the eix window: {err}");
    }
}

#[cfg(test)]
mod tests {
    /// The manifest names the library this crate produces; a rename that
    /// forgets the manifest would make the app fail to load with a bare
    /// "library not found". `android.app.lib_name` is `eix_android`, which is
    /// this crate's `[lib] name`, so the `.so` has to match it.
    #[test]
    fn the_manifest_library_name_matches_the_binary() {
        let manifest = include_str!("../AndroidManifest.xml");
        assert!(
            manifest.contains(r#"android:value="eix_android""#),
            "manifest lib_name must be eix_android"
        );
        assert!(
            manifest.contains(r#"android:name="android.app.NativeActivity""#),
            "the activity must be the framework NativeActivity"
        );
        assert!(
            !manifest.contains("kotlin")
                && !manifest.contains("android:name=\"dev.eix.android.MainActivity\""),
            "no Java or Kotlin activity may be declared"
        );
    }
}
