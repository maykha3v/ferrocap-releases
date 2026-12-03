// Embeds the app icon, full version info and an application manifest into Ferrocap.exe, so File
// Explorer and the taskbar show it, and so Windows and antivirus scanners see a normal, well-described
// desktop app (an exe with no publisher, copyright or manifest looks more suspicious to their heuristics).
fn main() {
    println!("cargo:rerun-if-changed=assets/ferrocap.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/ferrocap.ico");
        res.set("ProductName", "Ferrocap");
        res.set("FileDescription", "Ferrocap");
        res.set("CompanyName", "Ferrocap");
        res.set("LegalCopyright", "Copyright (C) 2026 Ferrocap");
        res.set("OriginalFilename", "Ferrocap.exe");
        res.set("InternalName", "Ferrocap");
        res.set("Comments", "Game clipping, screen recording and screenshots. https://ferrocap.xyz");
        res.set("ProductVersion", &version);
        res.set("FileVersion", &version);
        res.set_manifest(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="Ferrocap" version="1.0.0.0" processorArchitecture="amd64"/>
  <description>Ferrocap</description>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
</assembly>
"#,
        );
        if let Err(e) = res.compile() {
            println!("cargo:warning=could not embed resources: {e}");
        }
    }
}
