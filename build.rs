//! Build script.
//!
//! For Android, it links the shared C++ runtime (`libc++_shared.so` from the
//! NDK). The `oboe` crate ships Oboe as a prebuilt static library compiled
//! against libc++ but doesn't itself pull in the runtime symbols
//! (`__cxa_pure_virtual`, `__gxx_personality_v0`, etc.), so without this line
//! the final shared object fails to `dlopen` with "cannot locate symbol".
//! `cargo-apk2` automatically bundles `libc++_shared.so` next to our own `.so`
//! inside the APK's `lib/<ABI>/` directory whenever the link line mentions it.
//!
//! For Windows, it compiles what the graphics card runs, with the compiler that
//! is a part of Windows, and gives the program file its icon and its name.

#![deny(clippy::redundant_clone)]
#![deny(clippy::clone_on_copy)]
#![warn(clippy::clone_on_ref_ptr)]
#![warn(clippy::unnecessary_to_owned)]

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    match &*target_os {
        "android" => println!("cargo:rustc-link-lib=dylib=c++_shared"),
        "windows" => {
            #[cfg(windows)]
            {
                shaders::compile("src/window/draw.hlsl");
                resources::add("Sonzeira", "assets/icon.ico");
            }
            #[cfg(not(windows))]
            panic!("the app for Windows can only be built on Windows");
        }
        _ => {}
    }
}

#[cfg(windows)]
mod shaders {
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    /// The start of what every `ID3DBlob` can do.
    #[repr(C)]
    struct Methods {
        unknown: [usize; 3],
        data: unsafe extern "system" fn(*mut Blob) -> *const u8,
        size: unsafe extern "system" fn(*mut Blob) -> usize,
    }

    #[repr(C)]
    struct Blob(*const Methods);

    #[link(name = "d3dcompiler_47", kind = "raw-dylib")]
    unsafe extern "system" {
        fn D3DCompile(
            source: *const u8,
            length: usize,
            name: *const u8,
            defines: *const c_void,
            include: *const c_void,
            entry: *const u8,
            target: *const u8,
            flags: u32,
            effects: u32,
            code: *mut *mut Blob,
            errors: *mut *mut Blob,
        ) -> i32;
    }

    unsafe fn bytes<'a>(blob: *mut Blob) -> &'a [u8] {
        // SAFETY: the caller has a blob, which stays until this script ends.
        unsafe {
            let methods = &*(*blob).0;
            std::slice::from_raw_parts((methods.data)(blob), (methods.size)(blob))
        }
    }

    pub fn compile(path: &str) {
        println!("cargo:rerun-if-changed={path}");
        const OPTIMIZE_MOST: u32 = 1 << 15;
        const WARNINGS_ARE_ERRORS: u32 = 1 << 18;
        let source = std::fs::read(path).unwrap();
        let out = std::env::var_os("OUT_DIR").unwrap();
        for (entry, target) in [(c"corner", c"vs_4_0"), (c"pixel", c"ps_4_0")] {
            let (mut code, mut errors) = (null_mut(), null_mut());
            // SAFETY: the texts end with a zero, and both answers have a place.
            let code = unsafe {
                let result = D3DCompile(
                    source.as_ptr(),
                    source.len(),
                    null(),
                    null(),
                    null(),
                    entry.as_ptr().cast(),
                    target.as_ptr().cast(),
                    OPTIMIZE_MOST | WARNINGS_ARE_ERRORS,
                    0,
                    &mut code,
                    &mut errors,
                );
                if result < 0 {
                    let errors = if errors.is_null() { &[] } else { bytes(errors) };
                    panic!("{path}: {}", String::from_utf8_lossy(errors));
                }
                bytes(code)
            };
            let file = format!("{}.bin", entry.to_str().unwrap());
            std::fs::write(Path::new(&out).join(file), code).unwrap();
        }
    }
}

/// What Windows shows of the program file: its icon, its name and its version.
/// The linker takes them from a file like those of `rc.exe`, which this writes.
#[cfg(windows)]
mod resources {
    use std::env::var;
    use std::iter::once;

    const ICON: u16 = 3;
    const ICONS: u16 = 14;
    const VERSION: u16 = 16;

    pub fn add(name: &str, icon: &str) {
        println!("cargo:rerun-if-changed={icon}");
        let mut file = Vec::new();
        // Every such file begins with nothing.
        put(&mut file, 0, 0, &[]);
        put_icon(&mut file, &std::fs::read(icon).unwrap());
        put(&mut file, VERSION, 1, &version(name));
        let path = format!("{}\\program.res", var("OUT_DIR").unwrap());
        std::fs::write(&path, file).unwrap();
        // The one of GNU does not know such files.
        if var("CARGO_CFG_TARGET_ENV").unwrap() == "msvc" {
            println!("cargo:rustc-link-arg={path}");
        }
    }

    fn put(file: &mut Vec<u8>, kind: u16, number: u16, data: &[u8]) {
        let sizes = [data.len() as u32, 32];
        file.extend(sizes.into_iter().flat_map(u32::to_le_bytes));
        // Both could also be a text.
        let names = [0xffff, kind, 0xffff, number];
        file.extend(names.into_iter().flat_map(u16::to_le_bytes));
        // For all languages, and the rest has had no meaning for a long time.
        file.extend([0; 16]);
        file.extend(data);
        file.resize(file.len().next_multiple_of(4), 0);
    }

    /// An `.ico` begins with a list of its pictures. In a program, they have a
    /// number there and not a place.
    fn put_icon(file: &mut Vec<u8>, icon: &[u8]) {
        let (head, rest) = icon.split_at(6);
        let count = u16::from_le_bytes([head[4], head[5]]);
        let mut list = head.to_vec();
        for (number, entry) in (1..=count).zip(rest.as_chunks::<16>().0) {
            let [.., size, start] = *entry.as_chunks().0 else {
                unreachable!("an entry has four of them");
            };
            let [size, start] = [size, start].map(|n| u32::from_le_bytes(n) as usize);
            put(file, ICON, number, &icon[start..start + size]);
            list.extend(&entry[..12]);
            list.extend(number.to_le_bytes());
        }
        put(file, ICONS, 1, &list);
    }

    fn version(name: &str) -> Vec<u8> {
        let version = var("CARGO_PKG_VERSION").unwrap();
        let mut numbers = version.split(['.', '-']).map(|n| n.parse::<u32>().unwrap());
        let mut next = || numbers.next().unwrap();
        let (high, low) = (next() << 16 | next(), next() << 16);
        // The version of the file and of the product, and that it is a program
        // for Windows.
        let mut about = vec![0xfeef_04bd, 1 << 16, high, low, high, low];
        about.extend([0, 0, 0x4_0004, 1, 0, 0, 0]);
        let about: Vec<u8> = about.into_iter().flat_map(u32::to_le_bytes).collect();

        let texts = [
            ("FileDescription", name),
            ("FileVersion", &*version),
            ("ProductName", name),
            ("ProductVersion", &*version),
        ];
        let texts = texts.map(|(what, text)| part(what, &utf16(text), true, &[]));
        // For all languages, in Unicode.
        let texts = part("000004b0", &[], true, &texts);
        let texts = part("StringFileInfo", &[], true, &[texts]);
        let languages = part("Translation", &[0, 0, 0xb0, 0x04], false, &[]);
        let languages = part("VarFileInfo", &[], true, &[languages]);
        part("VS_VERSION_INFO", &about, false, &[texts, languages])
    }

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect()
    }

    /// A name, its value, and more of these. Each begins at a multiple of four.
    fn part(name: &str, value: &[u8], is_text: bool, parts: &[Vec<u8>]) -> Vec<u8> {
        let mut part = vec![0; 6];
        part.extend(utf16(name));
        for next in once(value).chain(parts.iter().map(|part| &**part)) {
            part.resize(part.len().next_multiple_of(4), 0);
            part.extend(next);
        }
        // Texts are counted in letters.
        let long = value.len() / if is_text { 2 } else { 1 };
        let head = [part.len(), long, is_text.into()].map(|n| (n as u16).to_le_bytes());
        part[..6].copy_from_slice(head.as_flattened());
        part
    }
}
