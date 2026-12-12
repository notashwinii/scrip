fn main() {
    println!(
        "scrip v{} ({})",
        env!("CARGO_PKG_VERSION"),
        scrip_core::APP_BUNDLE_ID
    );
}
