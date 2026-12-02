# Keeps all Cargo downloads, build output and temp files under E:\ClaudeTemp.
# Dot-source it before running cargo:   . .\scripts\env.ps1
$LynxStorage = 'E:\ClaudeTemp\lynx'
New-Item -ItemType Directory -Force "$LynxStorage\cargo-home", "$LynxStorage\target", "$LynxStorage\tmp" | Out-Null
$env:CARGO_HOME = "$LynxStorage\cargo-home"
$env:CARGO_TARGET_DIR = "$LynxStorage\target"
$env:TEMP = "$LynxStorage\tmp"
$env:TMP = "$LynxStorage\tmp"
# rustup and the toolchain stay where they are installed; only the cargo proxy is used from there.
