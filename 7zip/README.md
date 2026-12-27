# .midz in 7-Zip

A plugin that lets 7-Zip list, test and extract `.midz` archives, fast and max. For 64-bit 7-Zip on Windows. It can't make archives: use `midz a` for that.

Without it, 7-Zip finds the .xz streams inside an archive and shows those instead. What it extracts then is not a MIDI.

## Get it

Download [midz7z.dll](https://github.com/LexonBlackzz/midz/releases/download/latest/midz7z.dll) from the latest release.

Or build it yourself. You need [Rust](https://rustup.rs) with the Visual Studio C++ build tools, which its installer offers. In PowerShell:

    git clone https://github.com/LexonBlackzz/midz
    cd midz\7zip
    cargo build --release

This makes `midz\target\release\midz7z.dll`.

## Install it

1. Close all 7-Zip windows.
2. Open the folder 7-Zip is in, usually `C:\Program Files\7-Zip`.
3. Make a folder named `Formats` in it, if there is none.
4. Copy `midz7z.dll` into `Formats`. Windows asks for administrator rights.

Or in PowerShell as administrator, from the folder `midz7z.dll` is in:

    New-Item -ItemType Directory -Force "C:\Program Files\7-Zip\Formats"
    Copy-Item midz7z.dll "C:\Program Files\7-Zip\Formats"

## Check that it works

    & "C:\Program Files\7-Zip\7z.exe" i | Select-String midz

This should print a line with `midz` for the DLL and one for the format. Now right-click a `.midz` file and choose 7-Zip > Open archive: it shows the MIDIs and their real sizes.

Look at the size before you extract. A 1 MB archive can hold 142 GB of MIDI.

## If it doesn't

- **7-Zip shows one file without a proper name:** it opened the archive as xz. Either the DLL isn't in `Formats` next to the `7zFM.exe` you use, or the archive is damaged at the start.
- **The DLL doesn't load:** 7-Zip must be the 64-bit version. Help > About says `x64`.
- **It can't be replaced:** close 7-Zip first.

To remove it, delete `midz7z.dll` from `Formats`.
