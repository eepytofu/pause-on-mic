use std::path::{Path, PathBuf};

const APP_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <asmv3:application>
    <asmv3:windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
        let manifest = out_dir.join("app.manifest");
        let rc = out_dir.join("app.rc");
        std::fs::write(&manifest, APP_MANIFEST).expect("writing app.manifest");
        std::fs::write(&rc, resource_script(&manifest)).expect("writing app.rc");
        winresource::WindowsResource::new()
            .set_resource_file(&rc.to_string_lossy())
            .compile()
            .expect("embedding Windows resources");
    }
}

fn resource_script(manifest: &Path) -> String {
    let icon = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .join("assets/app.ico");
    let part = |k: &str| std::env::var(format!("CARGO_PKG_VERSION_{k}")).expect("package version");
    let (major, minor, patch) = (part("MAJOR"), part("MINOR"), part("PATCH"));
    let version = format!("{major},{minor},{patch},0");
    let text = format!("{major}.{minor}.{patch}");

    format!(
        r#"#pragma code_page(65001)
1 ICON "{icon}"
1 24 "{manifest}"
1 VERSIONINFO
FILEVERSION {version}
PRODUCTVERSION {version}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "ProductName", L"pause-on-mic"
      VALUE "FileDescription", L"pause-on-mic"
      VALUE "FileVersion", "{text}"
      VALUE "ProductVersion", "{text}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "/"),
        manifest = manifest.display().to_string().replace('\\', "/"),
    )
}
