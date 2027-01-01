use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    println!("cargo:rerun-if-env-changed=DESKTOP_BUILD_TIME_UNIX");
    println!("cargo:rerun-if-env-changed=DESKTOP_PUB_DATE");

    let build_time_unix = std::env::var("DESKTOP_BUILD_TIME_UNIX").unwrap_or_else(|_| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs().to_string())
            .unwrap_or_else(|_| String::from("0"))
    });
    let pub_date = std::env::var("DESKTOP_PUB_DATE").unwrap_or_default();

    println!("cargo:rustc-env=DESKTOP_BUILD_TIME_UNIX={build_time_unix}");
    println!("cargo:rustc-env=DESKTOP_PUB_DATE={pub_date}");

    tauri_build::build();
}
