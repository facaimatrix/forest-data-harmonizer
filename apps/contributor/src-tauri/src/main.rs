#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Tokio's worker threads default to a 2 MB stack. Debug builds of Polars
    // walk the query on that same thread and overflow it (exit 0xc00000fd)
    // during mapping and validation. RUST_MIN_STACK covers Polars' own pool.
    std::env::set_var("RUST_MIN_STACK", "33554432");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .thread_name("gfi-worker")
        .thread_stack_size(32 * 1024 * 1024)
        .enable_all()
        .build()
        .expect("failed to start the async runtime");
    tauri::async_runtime::set(runtime.handle().clone());
    let _runtime = runtime;
    contributor_lib::run();
}
