@echo off
rem Cross-compile static Linux ARM binaries for the Raspberry Pi.
rem Needs: rustup targets aarch64-unknown-linux-musl + armv7-unknown-linux-musleabihf,
rem        cargo install --locked cargo-zigbuild, and pip install ziglang.
call "R:\build tools\VC\Auxiliary\Build\vcvars64.bat" >nul
for /f "delims=" %%i in ('python -c "import ziglang,os;print(os.path.dirname(ziglang.__file__))"') do set "PATH=%%i;%PATH%"
cargo zigbuild --release --target aarch64-unknown-linux-musl || exit /b 1
cargo zigbuild --release --target armv7-unknown-linux-musleabihf || exit /b 1
echo Built:
echo   target\aarch64-unknown-linux-musl\release\nib      (64-bit Raspberry Pi OS)
echo   target\armv7-unknown-linux-musleabihf\release\nib  (32-bit Raspberry Pi OS)
