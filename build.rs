#[cfg(windows)]
fn build_windows() {
    let file = "src/platform/windows.cc";
    let file2 = "src/platform/windows_delete_test_cert.cc";
    let mut build = cc::Build::new();
    if !cfg!(feature = "flutter") {
        build.cpp(true).std("c++17").define("RUSTDESK_SCITER", None);
        println!("cargo:rerun-if-changed=flutter/windows/runner/service_control.h");
    }
    build.file(file).file(file2).compile("windows");
    println!("cargo:rustc-link-lib=WtsApi32");
    println!("cargo:rerun-if-changed={}", file);
    println!("cargo:rerun-if-changed={}", file2);
}

#[cfg(target_os = "macos")]
fn build_mac() {
    let file = "src/platform/macos.mm";
    let mut b = cc::Build::new();
    if let Ok(os_version::OsVersion::MacOS(v)) = os_version::detect() {
        let v = v.version;
        if v.contains("10.14") {
            b.flag("-DNO_InputMonitoringAuthStatus=1");
        }
    }
    b.flag("-std=c++17").file(file).file("src/microphone_forwarding/macos.mm").compile("macos");
    println!("cargo:rustc-link-lib=framework=CoreAudio");
    println!("cargo:rerun-if-changed=src/microphone_forwarding/macos.mm");
    println!("cargo:rerun-if-changed={}", file);
}

#[cfg(all(windows, feature = "inline"))]
fn build_manifest() {
    use std::io::Write;
    if std::env::var("PROFILE").unwrap() == "release" {
        let mut res = winres::WindowsResource::new();
        res.set_icon("res/icon.ico")
            .set_language(winapi::um::winnt::MAKELANGID(
                winapi::um::winnt::LANG_ENGLISH,
                winapi::um::winnt::SUBLANG_ENGLISH_US,
            ))
            .set_manifest_file("res/manifest.xml");
        match res.compile() {
            Err(e) => {
                write!(std::io::stderr(), "{}", e).unwrap();
                std::process::exit(1);
            }
            Ok(_) => {}
        }
    }
}

// bionic only exports getifaddrs()/freeifaddrs() from API 24, while the jniLibs
// are built against the API 21 sysroot (flutter/ndk_*.sh). webrtc-util calls
// them, so without this the android link fails on undefined symbols.
fn build_android_ifaddrs() {
    let file = "src/platform/android_ifaddrs.c";
    cc::Build::new().file(file).compile("android_ifaddrs");
    println!("cargo:rerun-if-changed={}", file);
}

fn install_android_deps() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if target_os != "android" {
        return;
    }
    let mut target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    if target_arch == "x86_64" {
        target_arch = "x64".to_owned();
    } else if target_arch == "x86" {
        target_arch = "x86".to_owned();
    } else if target_arch == "aarch64" {
        target_arch = "arm64".to_owned();
    } else {
        target_arch = "arm".to_owned();
    }
    let target = format!("{}-android", target_arch);
    let vcpkg_root = std::env::var("VCPKG_ROOT").unwrap();
    let mut path: std::path::PathBuf = vcpkg_root.into();
    if let Ok(vcpkg_root) = std::env::var("VCPKG_INSTALLED_ROOT") {
        path = vcpkg_root.into();
    } else {
        path.push("installed");
    }
    path.push(target);
    println!(
        "cargo:rustc-link-search={}",
        path.join("lib").to_str().unwrap()
    );
    println!("cargo:rustc-link-lib=ndk_compat");
    println!("cargo:rustc-link-lib=c++");
    println!("cargo:rustc-link-lib=OpenSLES");
}

/// Fork: a release build without the self-hosted server baked in (`RENDEZVOUS_SERVER` and
/// `RS_PUB_KEY`, read by `common::apply_build_time_server`) is refused. Once a baked build has
/// run, saving settings drops the stored server (it equals the built-in default), so a later
/// build without it would silently move that machine to the public RustDesk servers.
/// `ALLOW_BUILD_WITHOUT_SERVER=1` builds one anyway.
fn require_build_time_server() {
    for var in [
        "RENDEZVOUS_SERVER",
        "RS_PUB_KEY",
        "RELAY_SERVER",
        "ALLOW_BUILD_WITHOUT_SERVER",
        // src/fork_feed.rs
        "FORK_FEED_URL",
        "FORK_FEED_CERT_B64",
        "FORK_BUILD",
        // src/fork_access.rs
        "FORK_ENROLL_SECRET",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }
    let set = |var: &str| std::env::var(var).map_or(false, |v| !v.trim().is_empty());
    if std::env::var("PROFILE").as_deref() == Ok("release")
        && !(set("RENDEZVOUS_SERVER") && set("RS_PUB_KEY"))
        && std::env::var("ALLOW_BUILD_WITHOUT_SERVER").as_deref() != Ok("1")
    {
        panic!("release build without RENDEZVOUS_SERVER/RS_PUB_KEY: use the build wrapper that reads server-build.env, or set ALLOW_BUILD_WITHOUT_SERVER=1");
    }
    // src/fork_feed.rs: a feed build must know its own number, or it could never be offered the
    // right update (and the UI could not tell which build it is).
    if std::env::var("PROFILE").as_deref() == Ok("release") && set("FORK_FEED_URL") {
        let build = std::env::var("FORK_BUILD").unwrap_or_default();
        let n: u32 = build.trim().trim_start_matches(['b', 'B']).parse().unwrap_or(0);
        if n == 0 {
            panic!("FORK_FEED_URL is set but FORK_BUILD ({build:?}) is not a build number such as 40 or b40");
        }
        let secret = std::env::var("FORK_ENROLL_SECRET").unwrap_or_default();
        if secret.trim().len() != 64 || !secret.trim().chars().all(|c| c.is_ascii_hexdigit()) {
            panic!("FORK_FEED_URL is set but FORK_ENROLL_SECRET is not 64 hex digits");
        }
    }
}

fn main() {
    require_build_time_server();
    hbb_common::gen_version();
    install_android_deps();
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    // `cfg(windows)` here is the host: an Android build on a Windows host must not compile
    // the Windows sources, so check the target as well.
    #[cfg(all(windows, feature = "inline"))]
    if target_os == "windows" {
        build_manifest();
    }
    #[cfg(windows)]
    if target_os == "windows" {
        build_windows();
    }
    if target_os == "macos" {
        #[cfg(target_os = "macos")]
        build_mac();
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
    }
    if target_os == "android" {
        build_android_ifaddrs();
    }
    println!("cargo:rerun-if-changed=build.rs");
}
