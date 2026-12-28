fn main() {
    // 图标换了但 build.rs 没变时，Cargo 不会重跑这个脚本，Windows exe 里嵌的
    // 还是旧 resource.rc。把图标钉成构建依赖，换图标后一定重新生成。
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/icon.png");
    println!("cargo:rerun-if-changed=icons/32x32.png");
    println!("cargo:rerun-if-changed=icons/128x128.png");
    println!("cargo:rerun-if-changed=icons/128x128@2x.png");
    println!("cargo:rerun-if-changed=tauri.conf.json");

    // Windows 应用清单改由链接器生成，内容在 `windows.manifest`。
    //
    // 为什么不沿用 tauri-build 默认「塞进 resource.lib」的做法：构建脚本分不清
    // 这次在链接哪个目标，`cargo:rustc-link-arg` 对所有目标一视同仁。而 `cargo test`
    // 编出来的测试二进制不带 resource.lib，也就没有清单——Windows 会拿 comctl32 v5
    // 解析导入，tao 链接进来的 `TaskDialogIndirect` 等 v6 导出找不到，进程在进
    // main 之前就以 0xc0000139 退出，一条测试都跑不起来（而且没有任何输出）。
    //
    // 两边都要清单，偏偏又不能各给一份（resource.lib 里有一份、链接器再生成一份
    // 会报 CVT1100 资源重复），所以统一成「资源里不放，链接器给所有人生成」。
    // 清单内容和 tauri-build 的默认清单一样，运行时行为不变。
    #[cfg(windows)]
    {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("windows.manifest");
        println!("cargo:rerun-if-changed={}", manifest.display());
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
    }

    #[cfg(windows)]
    {
        let attrs = tauri_build::Attributes::new()
            .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
        tauri_build::try_build(attrs).expect("跑 tauri-build 失败");
    }
    #[cfg(not(windows))]
    tauri_build::build()
}
