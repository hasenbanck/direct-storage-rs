//! Generates the DirectStorage bindings from the `Microsoft.Direct3D.DirectStorage` headers.
//!
//! The pipeline mirrors windows-rs' own `tool_win32` and the `d3d12-agility` generator: headers
//! are captured with the pinned libclang and SAL shim of `windows-clang`, projected to reviewable
//! RDL, compiled to a `.winmd`, and projected to Rust with `windows-bindgen`.
//!
//! The capture is additive on top of the Win32 metadata shipped in `windows-default`: only
//! declarations in [`HEADERS`] are roots, and everything they reference that Win32 already defines
//! (`HANDLE`, `ID3D12Device`, ...) is treated as external, so only the DirectStorage surface ends
//! up in the RDL.
//!
//! `windows-clang` needs its matched `libclang.dll` and `windows_clang.dll` pair. Build it from a
//! windows-rs checkout at the tag matching the `windows-clang` version in `Cargo.toml`, then run
//! from the repository root:
//!
//! ```powershell
//! $env:LIBCLANG_PATH = cargo run -q -p tool-clang --manifest-path <windows-rs>\Cargo.toml -- path
//! cargo run -p api_gen
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use windows_clang::{Input, NamespaceRoots, Target, projection};

/// Pinned `Microsoft.Direct3D.DirectStorage` NuGet package version.
const DIRECT_STORAGE_VERSION: &str = "1.4.0";

/// Pinned Windows SDK, matching the version windows-rs 0.101 was generated from (`SDK_VERSION` in
/// windows-rs' `crates/tools/win32/src/main.rs`).
const SDK_VERSION: &str = "10.0.28000.2957";

/// Scratch directory for intermediate artifacts and omission reports.
const OUT_DIR: &str = "target/api_gen";

/// Committed per-header RDL snapshot, reviewable in pull requests.
const RDL_DIR: &str = "metadata";

/// The compiled metadata the bindings are generated from.
const WINMD: &str = "target/api_gen/DirectStorage.winmd";

/// The Win32 metadata from `windows-default`, written out as the capture exclusion reference.
const REFERENCE_WINMD: &str = "target/api_gen/Windows.Win32.winmd";

/// Generated bindings.
const BINDINGS: &str = "src/bindings.rs";

/// SAL capture shim, copied from windows-rs' `crates/tools/win32/src/sal.h`.
const SAL_SHIM: &str = "api_gen/src/sal.h";

/// Metadata attribute vocabulary, copied from windows-rs' `metadata/metadata.rdl`.
const METADATA_SEED: &str = "api_gen/src/metadata.rdl";

/// Same root namespace as windows-rs, so `windows-bindgen` maps `IUnknown`, `GUID`, `HRESULT`
/// and friends onto `windows-core`.
const ROOT: &str = "Windows.Win32";

/// Same preludes as `tool_win32`.
const SUPPORT_PRELUDE: &str = "#include <intsafe.h>\n";
const PRELUDE: &str = "#define SECURITY_WIN32\n#define WIN32_NO_STATUS\n#include <winsock2.h>\n#include <windows.h>\n#undef WIN32_NO_STATUS\n#include <ntstatus.h>\n";

/// Headers whose declarations and object-like macros are emitted.
const HEADERS: &[&str] = &["dstorage.h", "dstorageerr.h"];

/// Win32 types referenced by DirectStorage that are not generated, but imported from
/// `d3d12-agility` so that they are interchangeable with the rest of the D3D12 ecosystem.
const FROM_D3D12_AGILITY: &[&str] = &[
    "D3D12_BOX",
    "D3D12_TILED_RESOURCE_COORDINATE",
    "D3D12_TILE_REGION_SIZE",
    "HANDLE",
    "ID3D12Device",
    "ID3D12DeviceChild",
    "ID3D12Fence",
    "ID3D12Object",
    "ID3D12Pageable",
    "ID3D12Resource",
    "SIZE_T",
];

const TARGETS: [Target; 3] = [Target::X86, Target::X64, Target::Arm64];

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let time = std::time::Instant::now();

    let libclang = std::env::var_os("LIBCLANG_PATH").map(PathBuf::from).ok_or(
        "set `LIBCLANG_PATH` to the windows-clang native libraries; see `api_gen/src/main.rs`",
    )?;
    windows_clang_sys::load().map_err(|e| format!("failed to load libclang: {e}"))?;
    let resource = clang_resource_dir(&libclang)?;

    let out_dir = Path::new(OUT_DIR);
    std::fs::create_dir_all(out_dir)?;
    std::fs::write(REFERENCE_WINMD, windows_default::WIN32)?;
    let reference = windows_metadata::reader::Index::read(REFERENCE_WINMD)
        .ok_or("failed to read the `windows-default` Win32 metadata")?;
    let references = projection::References::new(&reference);

    let direct_storage =
        nuget_package("microsoft.direct3d.directstorage", DIRECT_STORAGE_VERSION).join("native");
    let direct_storage_include = direct_storage.join("include");
    // D3D12 deliberately comes from the pinned Windows SDK rather than the Agility SDK: its
    // declarations then match the reference winmd and are all treated as external. The few D3D12
    // types DirectStorage refers to are taken from `d3d12-agility` at compile time.
    let sdk = nuget_package("microsoft.windows.sdk.cpp", SDK_VERSION)
        .join("c")
        .join("Include")
        .join(marketing_dir(SDK_VERSION));

    let mut arguments = vec![
        "-fms-extensions".to_string(),
        "-include".into(),
        absolute(Path::new(SAL_SHIM))?,
        "-resource-dir".into(),
        absolute(&resource)?,
        "-isystem".into(),
        absolute(&direct_storage_include)?,
    ];
    for directory in ["ucrt", "um", "shared", "winrt", "cppwinrt"] {
        arguments.extend(["-isystem".into(), absolute(&sdk.join(directory))?]);
    }

    // Only the DirectStorage headers are roots; whatever they reference is pulled in as a
    // dependency, and resolved against the reference metadata where Win32 already defines it.
    let root_paths: Vec<_> = HEADERS
        .iter()
        .map(|header| direct_storage_include.join(header))
        .collect();

    // `size_t` is an implicit compiler typedef, which `windows-clang` does not publish, dropping
    // `IDStorageCompressionCodec`. Spell it as the explicit, equally pointer-sized `SIZE_T` from
    // `basetsd.h` in the DirectStorage headers only, so that it is projected as `usize`.
    let includes: String = std::iter::once("#define size_t SIZE_T\n".to_string())
        .chain(
            HEADERS
                .iter()
                .map(|header| format!("#include <{header}>\n")),
        )
        .chain(std::iter::once("#undef size_t\n".to_string()))
        .collect();
    let external_interfaces = references.native_interfaces()?;
    let inputs = [
        Input {
            name: "direct-storage.h".into(),
            source: format!("{SUPPORT_PRELUDE}{PRELUDE}{includes}"),
            macro_headers: HEADERS.iter().map(|header| header.to_string()).collect(),
            ..Default::default()
        },
        // `DEFINE_GUID` only emits values under `INITGUID`, like `tool_win32`'s GUID inputs.
        Input {
            name: "direct-storage-guid-definitions.h".into(),
            source: format!(
                "{SUPPORT_PRELUDE}{PRELUDE}#define INITGUID\n#include <guiddef.h>\n{includes}"
            ),
            ..Default::default()
        },
    ]
    .map(|input| Input {
        arguments: arguments.clone(),
        namespace_roots: NamespaceRoots::Binary,
        root_paths: Some(root_paths.clone()),
        external_interfaces: external_interfaces.clone(),
        ..input
    });

    println!(
        "Capturing {} headers for x86, x64, and ARM64",
        HEADERS.len()
    );
    let captured = windows_clang::capture_partial(&inputs, &TARGETS)?;
    let imports = dstorage_imports(&direct_storage)?;
    let options = projection::Options {
        imports: Some(&imports),
        references: Some(&references),
    };
    let result = projection::project_partial_with_options(captured, ROOT, &options)?;
    std::fs::write(
        out_dir.join("omissions.txt"),
        result.omissions.join("\n") + "\n",
    )?;
    let mut unowned: Vec<_> = result
        .omissions
        .iter()
        .filter_map(|omission| {
            let (_, rest) = omission.split_once("projection: function `")?;
            let (function, _) = rest.split_once("` has no configured DLL/export ownership")?;
            Some(function)
        })
        .collect();
    unowned.sort();
    unowned.dedup();
    if !unowned.is_empty() {
        return Err(format!("functions without an export in `dstorage.lib`: {unowned:?}").into());
    }
    let output = result.output;
    if output.partitions.is_empty() {
        return Err("no declarations could be projected; output is unchanged".into());
    }
    println!(
        "Projected {} records, {} enums, {} aliases, {} constants, {} functions and {} interfaces; {} omissions in {OUT_DIR}/omissions.txt",
        output.records,
        output.enums,
        output.aliases,
        output.constants,
        output.functions,
        output.interfaces,
        result.omissions.len(),
    );

    windows_rdl::reader()
        .input(METADATA_SEED)
        .input_texts(output.partitions.values().map(|partition| &partition.rdl))
        .reference(REFERENCE_WINMD)
        .output(WINMD)
        .write()?;
    write_partitions(Path::new(RDL_DIR), &output.partitions)?;

    // Select everything DirectStorage defines; the Win32 metadata only resolves what it refers to.
    let index = windows_metadata::reader::Index::read(WINMD).ok_or("failed to read winmd")?;
    let mut filters: Vec<String> = index
        .iter_items()
        .map(|(namespace, name, _)| format!("{namespace}.{name}"))
        .filter(|filter| !filter.starts_with("Windows.Win32.Metadata."))
        .collect();
    filters.sort();
    filters.dedup();

    // `--full` keeps the free-function wrappers, newtype handles (`HANDLE`, ...) and `_Impl`
    // traits of the 0.100 bindings; 0.101 defaults to a minimal style without them.
    let mut args = vec![
        "--in", "default", "--in", WINMD, "--out", BINDINGS, "--full",
    ];
    args.push("--filter");
    args.extend(filters.iter().map(String::as_str));
    windows_bindgen::bindgen(args);

    strip_d3d12_agility_types(BINDINGS)?;

    println!("Finished in {:.2}s", time.elapsed().as_secs_f32());
    Ok(())
}

/// Replaces the committed RDL snapshot, removing partitions that are no longer generated.
fn write_partitions(
    destination: &Path,
    partitions: &BTreeMap<String, projection::Partition>,
) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(destination)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "rdl") {
            std::fs::remove_file(&path)?;
        }
    }
    for (stem, partition) in partitions {
        let path = destination.join(format!("{stem}.rdl"));
        std::fs::write(&path, &partition.rdl).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// Reads which DLL exports each function from the `dstorage.lib` import library of every target.
fn dstorage_imports(
    direct_storage: &Path,
) -> Result<projection::Imports, Box<dyn std::error::Error>> {
    let mut imports = projection::Imports::default();
    for target in TARGETS {
        let (arch, machine) = match target {
            Target::X86 => ("x86", 0x14C),
            Target::X64 => ("x64", 0x8664),
            Target::Arm64 => ("ARM64", 0xAA64),
        };
        let path = direct_storage.join("lib").join(arch).join("dstorage.lib");
        let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let symbols = imports.symbols.entry(target).or_default();
        for import in windows_rdl::implib::read(&bytes)? {
            if import.machine != machine || import.kind != windows_rdl::implib::ImportKind::Code {
                continue;
            }
            // Like `tool_win32`, publish ordinal-only imports under their declaration name, which
            // is what `name: None` falls back to.
            let name = match import.name {
                windows_rdl::implib::ImportName::Name(name) => Some(name),
                windows_rdl::implib::ImportName::Ordinal(_) => None,
            };
            symbols.entry(import.symbol).or_insert(projection::Import {
                library: import.dll,
                name,
            });
        }
    }
    Ok(imports)
}

/// `windows-bindgen` copies every referenced type into the bindings, and cannot refer to another
/// crate instead. Remove the items (including their vtables, impls and macro invocations) that
/// are imported from `d3d12-agility` instead, leaving the rest of the formatted output intact.
fn strip_d3d12_agility_types(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    use syn::spanned::Spanned;

    let source = std::fs::read_to_string(path)?;
    let file = syn::parse_file(&source)?;

    let is_stripped = |ident: &syn::Ident| {
        let ident = ident.to_string();
        let ident = ident
            .strip_suffix("_Vtbl")
            .or_else(|| ident.strip_suffix("_Impl"))
            .unwrap_or(&ident);
        FROM_D3D12_AGILITY.contains(&ident)
    };

    // 1-based, inclusive line ranges of the items to remove.
    let mut removed = Vec::new();
    for item in &file.items {
        let stripped = match item {
            syn::Item::Struct(item) => is_stripped(&item.ident),
            syn::Item::Union(item) => is_stripped(&item.ident),
            syn::Item::Type(item) => is_stripped(&item.ident),
            syn::Item::Trait(item) => is_stripped(&item.ident),
            syn::Item::Impl(item) => match &*item.self_ty {
                syn::Type::Path(ty) => is_stripped(&ty.path.segments.last().unwrap().ident),
                _ => false,
            },
            // `define_interface!(ID3D12Device, ...)` and `interface_hierarchy!(ID3D12Device, ...)`
            syn::Item::Macro(item) => match item.mac.tokens.clone().into_iter().next() {
                Some(proc_macro2::TokenTree::Ident(ident)) => is_stripped(&ident),
                _ => false,
            },
            _ => false,
        };
        if stripped {
            // Include the attributes (`#[repr(C)]`, `#[derive(..)]`, ...) above the item.
            let start = item_attrs(item)
                .first()
                .map_or(item.span().start().line, |attr| attr.span().start().line);
            removed.push(start..=item.span().end().line);
        }
    }

    let mut output = String::with_capacity(source.len());
    output.push_str(
        "// Bindings generated by `api_gen` with `windows-clang` and `windows-bindgen` 0.101\n\n",
    );
    output.push_str("#![allow(\n    non_snake_case,\n    non_upper_case_globals,\n    non_camel_case_types,\n    dead_code,\n    clippy::all\n)]\n\n");
    output.push_str("use d3d12_agility::*;\n\n");
    for (line, text) in (1..).zip(source.lines()) {
        if !removed.iter().any(|range| range.contains(&line)) {
            output.push_str(text);
            output.push('\n');
        }
    }
    std::fs::write(path, output)?;
    Ok(())
}

fn item_attrs(item: &syn::Item) -> &[syn::Attribute] {
    match item {
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        _ => &[],
    }
}

/// Clang's own headers (`intrin.h`, ...) for the pinned LLVM version, from the LLVM archive that
/// windows-rs' `tool-clang` builds the native libraries against, unless `CLANG_RESOURCE_DIR` is set.
fn clang_resource_dir(libclang: &Path) -> Result<PathBuf, String> {
    if let Some(directory) = std::env::var_os("CLANG_RESOURCE_DIR") {
        return Ok(directory.into());
    }
    let major = windows_clang_sys::LIBCLANG_VERSION
        .split('.')
        .next()
        .unwrap();
    let directory = libclang
        .join("..")
        .join("llvm")
        .join("lib")
        .join("clang")
        .join(major);
    if directory.join("include").join("intrin.h").is_file() {
        Ok(directory)
    } else {
        Err(format!(
            "no clang resource headers in `{}`; set `CLANG_RESOURCE_DIR`",
            directory.display()
        ))
    }
}

fn absolute(path: &Path) -> Result<String, std::io::Error> {
    Ok(std::fs::canonicalize(path)?.display().to_string())
}

/// `10.0.28000.2957` -> `10.0.28000.0`, the directory name the SDK packages use.
fn marketing_dir(version: &str) -> String {
    let mut parts = version.split('.');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(major), Some(minor), Some(build)) => format!("{major}.{minor}.{build}.0"),
        _ => panic!("`{version}` is not a `major.minor.build[.revision]` version"),
    }
}

/// Resolves an exact NuGet package from the global packages folder, downloading it when missing.
fn nuget_package(id: &str, version: &str) -> PathBuf {
    let root = match std::env::var_os("NUGET_PACKAGES") {
        Some(directory) => PathBuf::from(directory),
        None => PathBuf::from(std::env::var_os("USERPROFILE").expect("`USERPROFILE` is not set"))
            .join(".nuget")
            .join("packages"),
    };
    let package = root.join(id).join(version);
    if package.is_dir() {
        return package;
    }

    let staging = root
        .join(id)
        .join(format!(".{version}.{}.partial", std::process::id()));
    std::fs::create_dir_all(&staging).unwrap();
    let archive = staging.with_extension("nupkg");
    let url = format!("https://www.nuget.org/api/v2/package/{id}/{version}");
    let status = system_tool("curl.exe")
        .args(["-sSfL", &url, "-o"])
        .arg(&archive)
        .status()
        .expect("failed to run `curl`");
    assert!(status.success(), "failed to download {url}");
    let status = system_tool("tar.exe")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(&staging)
        .status()
        .expect("failed to run `tar`");
    assert!(status.success(), "failed to extract {url}");
    std::fs::remove_file(&archive).ok();
    // Another process may have published the package concurrently.
    if std::fs::rename(&staging, &package).is_err() {
        assert!(
            package.is_dir(),
            "failed to publish `{}`",
            package.display()
        );
        std::fs::remove_dir_all(&staging).ok();
    }
    package
}

/// Prefers the `curl`/`tar` bundled with Windows over shadowing tools on `PATH`.
fn system_tool(exe: &str) -> std::process::Command {
    let system32 = std::env::var_os("SystemRoot")
        .map(|root| Path::new(&root).join("System32").join(exe))
        .filter(|path| path.is_file());
    std::process::Command::new(system32.as_deref().unwrap_or(Path::new(exe)))
}
