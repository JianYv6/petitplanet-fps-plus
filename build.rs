use std::path::PathBuf;

fn parse_pkg_version_quad() -> (u16, u16, u16, u16) {
    let raw = std::env::var("APP_VERSION_TAG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.5.0".into()));
    let trimmed = raw
        .trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or(raw.trim());
    let mut core_end = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        if ch.is_ascii_digit() || ch == '.' {
            core_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    let core = trimmed[..core_end].trim_end_matches('.');
    let mut parts = core.split('.');
    let major = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let minor = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(5);
    let patch = parts.next().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    (major, minor, patch, 0)
}

fn main() {
    println!("cargo:rerun-if-env-changed=APP_VERSION_TAG");
    println!("cargo:rerun-if-env-changed=PETITPLANET_UPDATE_REPO");

    // Slint UI 编译期嵌入
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent".into()),
    )
    .expect("slint compile failed");

    // Windows 资源：图标 + manifest + 版本信息
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("windows") {
        return;
    }
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let cross = cfg!(not(target_os = "windows"));
    let out = std::env::var("OUT_DIR").unwrap();

    let (v_maj, v_min, v_pat, v_bld) = parse_pkg_version_quad();
    let ver_comma = format!("{v_maj},{v_min},{v_pat},{v_bld}");
    let ver_dot = format!("{v_maj}.{v_min}.{v_pat}.{v_bld}");

    if msvc {
        // 便携 MSVC 环境（无 Visual Studio）里 winres 找不到 rc.exe，
        // 这里直接调用 PATH 中的 rc.exe；交叉编译时用 llvm-rc。
        // 注意：rc 的 StringFileInfo 不吃非 ASCII 字符，版本信息一律写英文。
        let rc_exe = if cross {
            "llvm-rc".to_string()
        } else {
            match find_in_path("rc.exe") {
                Some(p) => p.to_string_lossy().into_owned(),
                None => return winres_fallback(cross, &out, &ver_dot),
            }
        };

        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        // rc 会把路径里的 \2xx 当八进制转义（\2026 -> ?6），统一用正斜杠
        let slash_dir = manifest_dir.replace('\\', "/");
        let rc_body = format!(
            r#"#pragma code_page(65001)
1 VERSIONINFO
FILEVERSION {ver_comma}
PRODUCTVERSION {ver_comma}
FILEOS 0x40004
FILETYPE 0x1
{{
BLOCK "StringFileInfo"
{{
BLOCK "000004b0"
{{
VALUE "ProductName", "PetitPlanet FPS+"
VALUE "FileDescription", "PetitPlanet FPS+ frame-rate unlocker"
VALUE "FileVersion", "{ver_dot}"
VALUE "ProductVersion", "{ver_dot}"
VALUE "LegalCopyright", "MIT License"
}}
}}
BLOCK "VarFileInfo"
{{
VALUE "Translation", 0x0, 0x04b0
}}
}}
1 ICON "{dir}/assets/icon.ico"
1 24 "{dir}/app.manifest"
"#,
            dir = slash_dir
        );
        let rc_path = format!("{}/resource.rc", out);
        let res_path = format!("{}/resource.res", out);
        std::fs::write(&rc_path, rc_body).expect("write rc");
        // 老版 rc.exe 对 /fo 报 RC1107，改为在输出目录内直接编译（默认产出 resource.res）；
        // llvm-rc 则用 /fo 显式指定。
        let mut cmd = std::process::Command::new(&rc_exe);
        cmd.current_dir(&out);
        if cross {
            cmd.arg("/fo").arg(&res_path);
        }
        let status = cmd
            .arg("resource.rc")
            .status()
            .unwrap_or_else(|e| panic!("failed to run {rc_exe}: {e}"));
        assert!(status.success(), "resource compile failed ({rc_exe})");
        println!("cargo:rustc-link-arg-bins={}", res_path);
        println!("cargo:rerun-if-changed=assets/icon.ico");
        println!("cargo:rerun-if-changed=app.manifest");
    } else {
        winres_fallback(cross, &out, &ver_dot);
    }
}

/// 完整 VS / mingw 环境下的资源注入（兜底路径）
fn winres_fallback(cross: bool, out: &str, ver_dot: &str) {
    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    res.set_manifest_file("app.manifest");
    res.set("ProductName", "PetitPlanet FPS+");
    res.set("FileDescription", "PetitPlanet FPS+ frame-rate unlocker");
    res.set("FileVersion", ver_dot);
    res.set("ProductVersion", ver_dot);
    res.set("LegalCopyright", "MIT License");
    if cross {
        res.set_windres_path("x86_64-w64-mingw32-windres");
    }
    res.compile().expect("winres compile failed");
    if cross {
        println!("cargo:rustc-link-arg-bins={}/resource.o", out);
    }
}

/// 在 PATH 里查找可执行文件
fn find_in_path(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
