use crate::log_msg;
use crate::logmsg::emit_msg;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tauri::Emitter;
use tauri::Manager;

#[derive(Clone, serde::Serialize)]
pub struct LogPayload {
    pub container: String,
    pub message: String,
    pub log_type: String,
}

// Reconstructs the API key from the XOR-obfuscated PATCHER_API_KEY_ENC/
// PATCHER_API_KEY_MASK build-time env vars (see build.rs) instead of
// embedding it as a plain string literal; see build.rs's emit_obfuscated_key
// doc comment for what this does and doesn't protect against.
pub fn api_key() -> String {
    let (Some(enc), Some(mask)) = (
        option_env!("PATCHER_API_KEY_ENC"),
        option_env!("PATCHER_API_KEY_MASK"),
    ) else {
        return String::new();
    };
    let parse = |s: &str| -> Vec<u8> { s.split(',').filter_map(|b| b.parse().ok()).collect() };
    let (cipher, mask) = (parse(enc), parse(mask));
    if mask.is_empty() {
        return String::new();
    }
    cipher
        .iter()
        .enumerate()
        .map(|(i, b)| (b ^ mask[i % mask.len()]) as char)
        .collect()
}

/// Sends untranslated text to a frontend log console. Only for text that is
/// data rather than prose (tool output, raw error text); prose goes through
/// `logmsg::emit_msg` so it can be translated.
pub fn emit_log(app: &tauri::AppHandle, container: &str, msg: &str, log_type: &str) {
    let _ = app.emit(
        "app-log",
        LogPayload {
            container: container.to_string(),
            message: msg.to_string(),
            log_type: log_type.to_string(),
        },
    );
}

// Helper: robust cleanup with retries
pub fn robust_cleanup(path: &Path) -> bool {
    if !path.exists() {
        return true;
    }
    // * Locked RTX packs (see packguard) cannot be deleted until unlocked.
    crate::packguard::unlock_path(path);
    for _ in 0..3 {
        let res = if path.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        if res.is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    false
}

// Helper: collect files for deterministic zip
pub fn collect_files(
    root: &Path,
    current: &Path,
    files: &mut Vec<(PathBuf, String)>,
) -> Result<(), String> {
    if current.is_dir() {
        for entry in std::fs::read_dir(current).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            collect_files(root, &path, files)?;
        }
    } else if current.is_file() {
        let rel_path = current
            .strip_prefix(root)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace("\\", "/");
        files.push((current.to_path_buf(), rel_path));
    }
    Ok(())
}

// Helper: deterministic ZIP packer. `exclude_names` filters out any file
// whose exact filename matches, at any depth — used so Create Patch's
// decrypted-source zip (the reference baked into decrypted.vcdiff) can match
// the same files normalize_extracted_pack strips from a real end-user's pack
// before applying that patch (contents.json/signatures.json/splashes.json/
// sounds.json). Without this, the two "source" byte streams never agree and
// xdelta3 fails with a target window checksum mismatch on ANY pack that
// still has those files, which a genuine pre-decrypted copy usually does.
pub fn pack_folder_impl(
    app: Option<&tauri::AppHandle>,
    folder_path: &Path,
    output_zip: &Path,
    container: &str,
    exclude_names: &[String],
) -> Result<(), String> {
    let mut files: Vec<(PathBuf, String)> = Vec::new();
    collect_files(folder_path, folder_path, &mut files)?;
    if !exclude_names.is_empty() {
        files.retain(|(path, _)| {
            path.file_name()
                .and_then(|n| n.to_str())
                .map(|name| !exclude_names.iter().any(|e| e == name))
                .unwrap_or(true)
        });
    }
    files.sort_by(|a, b| a.1.cmp(&b.1));

    if let Some(app_handle) = app {
        emit_msg(
            app_handle,
            container,
            &log_msg!("log.backend.zip.scanning", path = format!("{:?}", folder_path)),
            "info",
        );
        emit_msg(
            app_handle,
            container,
            &log_msg!("log.backend.zip.found", count = files.len()),
            "info",
        );
    }

    write_stored_zip(&files, output_zip)?;
    if let Some(app_handle) = app {
        emit_msg(
            app_handle,
            container,
            &log_msg!("log.backend.zip.done", path = format!("{:?}", output_zip)),
            "success",
        );
    }
    Ok(())
}

// The RTX patches are xdelta diffs against the archive pack_folder_impl
// writes, so its bytes must never change: not with a zip crate update (zip 9
// writes "version made by" 0x000a where the 4.6.1 builds that made every
// published patch wrote 0x030a), and not between the desktop app and the Web
// Patcher (rtx.chaosdev.dev/webpatcher, webpatcher/lib/zipstore.js), which
// builds the same archive in the browser. Hence a fixed, hand-written format,
// byte-identical to zip 4.6.1 with CompressionMethod::Stored and a
// 1980-01-01 00:00 timestamp:
//   local header: version 10, flags 0 (0x0800 if the name is not ASCII),
//     method 0, DOS time 0x0000, date 0x0021, CRC-32, sizes, no extra field
//   central header: made by 0x030a (Unix, 1.0), external attrs 0o100644 << 16
//   end of central directory without comment; no ZIP64.
// `files` must already be sorted by name.
const ZIP_DOS_TIME: u16 = 0x0000;
const ZIP_DOS_DATE: u16 = 0x0021;

pub fn write_stored_zip(files: &[(PathBuf, String)], output_zip: &Path) -> Result<(), String> {
    let file = File::create(output_zip).map_err(|e| format!("Failed to create zip: {}", e))?;
    let mut out = std::io::BufWriter::with_capacity(1 << 20, file);
    let mut central: Vec<u8> = Vec::new();
    let mut offset: u64 = 0;

    if files.len() > 0xffff {
        return Err("Too many files for a non-ZIP64 archive".to_string());
    }

    for (abs_path, rel_path) in files {
        let data = std::fs::read(abs_path)
            .map_err(|e| format!("Failed to read file {:?}: {}", abs_path, e))?;
        let name = rel_path.as_bytes();
        if data.len() as u64 >= 0xffff_ffff || offset >= 0xffff_ffff || name.len() > 0xffff {
            return Err(format!("{} is too large for a non-ZIP64 archive", rel_path));
        }
        let crc = crc32fast::hash(&data);
        let size = data.len() as u32;
        let flags: u16 = if name.is_ascii() { 0 } else { 0x0800 };

        let mut lfh = Vec::with_capacity(30 + name.len());
        lfh.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        lfh.extend_from_slice(&10u16.to_le_bytes());
        lfh.extend_from_slice(&flags.to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes());
        lfh.extend_from_slice(&ZIP_DOS_TIME.to_le_bytes());
        lfh.extend_from_slice(&ZIP_DOS_DATE.to_le_bytes());
        lfh.extend_from_slice(&crc.to_le_bytes());
        lfh.extend_from_slice(&size.to_le_bytes());
        lfh.extend_from_slice(&size.to_le_bytes());
        lfh.extend_from_slice(&(name.len() as u16).to_le_bytes());
        lfh.extend_from_slice(&0u16.to_le_bytes());
        lfh.extend_from_slice(name);
        out.write_all(&lfh).map_err(|e| format!("Failed to write zip: {}", e))?;
        out.write_all(&data).map_err(|e| format!("Failed to write zip: {}", e))?;

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&0x030au16.to_le_bytes());
        central.extend_from_slice(&10u16.to_le_bytes());
        central.extend_from_slice(&flags.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&ZIP_DOS_TIME.to_le_bytes());
        central.extend_from_slice(&ZIP_DOS_DATE.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0u8; 8]); // extra, comment, disk, internal attrs
        central.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
        central.extend_from_slice(&(offset as u32).to_le_bytes());
        central.extend_from_slice(name);

        offset += lfh.len() as u64 + data.len() as u64;
    }

    if offset >= 0xffff_ffff || central.len() as u64 >= 0xffff_ffff {
        return Err("Pack too large for a non-ZIP64 archive".to_string());
    }
    out.write_all(&central).map_err(|e| format!("Failed to write zip: {}", e))?;
    let mut eocd = Vec::with_capacity(22);
    eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd.extend_from_slice(&[0u8; 4]); // disk numbers
    eocd.extend_from_slice(&(files.len() as u16).to_le_bytes());
    eocd.extend_from_slice(&(files.len() as u16).to_le_bytes());
    eocd.extend_from_slice(&(central.len() as u32).to_le_bytes());
    eocd.extend_from_slice(&(offset as u32).to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    out.write_all(&eocd).map_err(|e| format!("Failed to write zip: {}", e))?;
    out.flush().map_err(|e| format!("Failed to finalize zip: {}", e))?;
    Ok(())
}

// Helper: zip/mcpack extraction with smart folder unwrapping
pub fn extract_archive_impl(
    app: Option<&tauri::AppHandle>,
    zip_path: &Path,
    output_dir: &Path,
    container: &str,
) -> Result<(), String> {
    let file = File::open(zip_path).map_err(|e| format!("Failed to open zip: {}", e))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("Failed to read zip: {}", e))?;

    if output_dir.exists() {
        if let Some(app_handle) = app {
            emit_msg(
                app_handle,
                container,
                &log_msg!("log.backend.extract.cleaning", path = format!("{:?}", output_dir)),
                "info",
            );
        }
        let _ = std::fs::remove_dir_all(output_dir);
    }
    std::fs::create_dir_all(output_dir)
        .map_err(|e| format!("Failed to create output dir: {}", e))?;

    if let Some(app_handle) = app {
        emit_msg(
            app_handle,
            container,
            &log_msg!(
                "log.backend.extract.start",
                path = format!("{:?}", zip_path),
                count = archive.len()
            ),
            "info",
        );
    }

    for i in 0..archive.len() {
        let mut file = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip file: {}", e))?;
        let outpath = match file.enclosed_name() {
            Some(path) => output_dir.join(path),
            None => continue,
        };

        if file
            .name()
            .map_err(|e| format!("Failed to read zip entry name: {}", e))?
            .ends_with('/')
        {
            std::fs::create_dir_all(&outpath)
                .map_err(|e| format!("Failed to create directory: {}", e))?;
        } else {
            if let Some(p) = outpath.parent() {
                if !p.exists() {
                    std::fs::create_dir_all(p)
                        .map_err(|e| format!("Failed to create directory: {}", e))?;
                }
            }
            let mut outfile = File::create(&outpath)
                .map_err(|e| format!("Failed to create output file: {}", e))?;
            std::io::copy(&mut file, &mut outfile)
                .map_err(|e| format!("Failed to copy file contents: {}", e))?;
        }
    }

    // Smart folder detection: if the extract_dir contains only a single directory, move all its contents up
    let mut entries = Vec::new();
    if let Ok(rd) = std::fs::read_dir(output_dir) {
        for entry in rd.flatten() {
            entries.push(entry.path());
        }
    }
    if entries.len() == 1 && entries[0].is_dir() {
        let single_dir = &entries[0];
        if let Some(app_handle) = app {
            emit_msg(
                app_handle,
                container,
                &log_msg!(
                    "log.backend.extract.unwrap",
                    name = format!("{:?}", single_dir.file_name().unwrap())
                ),
                "info",
            );
        }
        if let Ok(rd) = std::fs::read_dir(single_dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                let dest = output_dir.join(path.file_name().unwrap());
                if let Some(app_handle) = app {
                    emit_msg(
                        app_handle,
                        container,
                        &log_msg!(
                            "log.backend.extract.movingUp",
                            name = format!("{:?}", path.file_name().unwrap())
                        ),
                        "info",
                    );
                }
                std::fs::rename(&path, &dest)
                    .map_err(|e| format!("Failed to move file during smart unwrap: {}", e))?;
            }
        }
        let _ = std::fs::remove_dir(single_dir);
    }

    if let Some(app_handle) = app {
        emit_msg(
            app_handle,
            container,
            &log_msg!("log.backend.extract.done", path = format!("{:?}", output_dir)),
            "success",
        );
    }
    Ok(())
}

// Helper: extract pack version from en_US.lang
/// The pack version as the pack's own name states it ("Actions & Stuff 1.11.1" in
/// texts/en_US.lang). Unlike `get_lang_version` this never falls back to manifest.json,
/// whose version number is not the pack version, so it is safe to compare against the
/// versions patches are published for.
pub fn get_pack_name_version(path: &Path) -> Option<String> {
    let lang_path = path.join("texts").join("en_US.lang");
    if let Ok(content) = std::fs::read_to_string(&lang_path) {
        for line in content.lines() {
            if line.starts_with("pack.name=") {
                if let Some(idx) = line.find("Actions & Stuf") {
                    let raw_ver = &line[idx + 14..];
                    let clean_ver: String = raw_ver
                        .chars()
                        .filter(|c| c.is_numeric() || *c == '.')
                        .collect();
                    let clean_ver = clean_ver.trim_matches('.').to_string();
                    if !clean_ver.is_empty() {
                        return Some(clean_ver);
                    }
                }
            }
        }
    }
    None
}

/// "v1.11.0" and "1.11" name the same pack version: drop the prefix and trailing zeros.
pub fn normalize_pack_version(v: &str) -> String {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let mut parts: Vec<&str> = v.split('.').collect();
    while parts.len() > 1 && parts.last().is_some_and(|p| p.chars().all(|c| c == '0')) {
        parts.pop();
    }
    parts.join(".")
}

/// The pack's own revision from manifest.json `header.version`, e.g. "1.1.65".
/// Oreville ships silent Marketplace updates that keep the display name
/// ("Actions & Stuff 1.12"), the file count and the logo but re-encrypt every
/// file; only this number tells such revisions apart, and a patch only fits
/// the exact revision it was built from.
pub fn get_manifest_version(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path.join("manifest.json")).ok()?;
    let val: serde_json::Value = serde_json::from_str(&content).ok()?;
    let version = val.get("header")?.get("version")?;
    if let Some(arr) = version.as_array() {
        let parts: Vec<String> = arr.iter().map(|v| v.as_u64().map(|n| n.to_string())).collect::<Option<_>>()?;
        (!parts.is_empty()).then(|| parts.join("."))
    } else {
        version.as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }
}

pub fn get_lang_version(path: &Path) -> Option<String> {
    let lang_path = path.join("texts").join("en_US.lang");
    if !lang_path.exists() {
        return None;
    }
    if let Some(version) = get_pack_name_version(path) {
        return Some(version);
    }

    // Fallback to manifest.json
    let manifest_path = path.join("manifest.json");
    if manifest_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&manifest_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(header) = val.get("header") {
                    if let Some(version) = header.get("version") {
                        if let Some(arr) = version.as_array() {
                            let mut ver_str = String::new();
                            for (i, v) in arr.iter().enumerate() {
                                if i > 0 {
                                    ver_str.push('.');
                                }
                                ver_str.push_str(&v.to_string());
                            }
                            if !ver_str.is_empty() {
                                return Some(ver_str);
                            }
                        } else if let Some(s) = version.as_str() {
                            return Some(s.to_string());
                        }
                    }
                }
            }
        }
    }

    None
}

// Helper: get standard Minecraft com.mojang paths
pub fn get_mojang_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let local_app_data = std::env::var("LOCALAPPDATA").ok().map(PathBuf::from);
    let app_data = std::env::var("APPDATA").ok().map(PathBuf::from);

    if let Some(ref lad) = local_app_data {
        paths.push(
            lad.join(r"Packages\Microsoft.MinecraftUWP_8wekyb3d8bbwe\LocalState\games\com.mojang"),
        );
        paths.push(lad.join(
            r"Packages\Microsoft.MinecraftWindowsBeta_8wekyb3d8bbwe\LocalState\games\com.mojang",
        ));
    }

    if let Some(ref ad) = app_data {
        paths.push(ad.join(r"Minecraft Bedrock\games\com.mojang"));
        paths.push(ad.join(r"Minecraft Bedrock Preview\games\com.mojang"));

        let users_dir = ad.join(r"Minecraft Bedrock\Users");
        if users_dir.exists() {
            if let Ok(entries) = std::fs::read_dir(users_dir) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        paths.push(entry.path().join(r"games\com.mojang"));
                    }
                }
            }
        }
    }

    paths.retain(|p| p.exists());
    paths
}

// Helper: the actual install targets for a finished pack. Same base locations
// as get_mojang_paths(), except for per-user Bedrock profiles it only
// installs to "Shared" — a pack placed there is picked up regardless of
// which Windows/Xbox profile is signed in, so also installing into every
// other specific-user folder is redundant (and needlessly multiplies the
// install size/copy time for however many profiles happen to exist on the
// machine). get_mojang_paths() itself is left covering every profile folder
// still, since get_cleanable_packs uses it to find remnants left behind
// anywhere — including a specific-user folder an older version of this tool
// installed into before this existed.
pub fn get_install_target_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let local_app_data = std::env::var("LOCALAPPDATA").ok().map(PathBuf::from);
    let app_data = std::env::var("APPDATA").ok().map(PathBuf::from);

    if let Some(ref lad) = local_app_data {
        paths.push(
            lad.join(r"Packages\Microsoft.MinecraftUWP_8wekyb3d8bbwe\LocalState\games\com.mojang"),
        );
        paths.push(lad.join(
            r"Packages\Microsoft.MinecraftWindowsBeta_8wekyb3d8bbwe\LocalState\games\com.mojang",
        ));
    }

    if let Some(ref ad) = app_data {
        paths.push(ad.join(r"Minecraft Bedrock\games\com.mojang"));
        paths.push(ad.join(r"Minecraft Bedrock Preview\games\com.mojang"));
        paths.push(ad.join(r"Minecraft Bedrock\Users\Shared\games\com.mojang"));
    }

    paths.retain(|p| p.exists());
    paths
}

/// Header uuid the RTX template gives a patched pack (the unencrypted variant).
const RTX_PACK_UUID: &str = "b47620d0-4e49-4e34-8175-4adfddb8a2d8";
/// Header uuid of the Marketplace Actions & Stuff, kept by the encrypted variant.
const ANS_MARKETPLACE_UUID: &str = "2cf066eb-1254-4b7d-affb-80fe3216b18c";

/// Whether `dir` holds an Actions & Stuff RTX pack, judged by its manifest:
/// the RTX uuid, or the Marketplace A&S uuid with "RTX" in the pack's name
/// (so a plain copy of A&S itself is never offered for deletion). The name
/// may be a `pack.name` key, then it is read from `texts/en_US.lang`.
pub fn is_rtx_pack_by_manifest(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("manifest.json")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) else {
        return false;
    };
    let uuid = manifest["header"]["uuid"].as_str().unwrap_or("").to_lowercase();
    if uuid == RTX_PACK_UUID {
        return true;
    }
    if uuid != ANS_MARKETPLACE_UUID {
        return false;
    }
    let mut name = manifest["header"]["name"].as_str().unwrap_or("").to_string();
    if name == "pack.name" {
        name = std::fs::read_to_string(dir.join("texts").join("en_US.lang"))
            .ok()
            .and_then(|lang| {
                lang.lines()
                    .find_map(|l| l.strip_prefix("pack.name=").map(|v| v.split('\t').next().unwrap_or("").to_string()))
            })
            .unwrap_or_default();
    }
    name.contains("RTX")
}

// Helper: scan a com.mojang directory for cleanable packs matching prefixes
pub fn scan_cleanable_packs_in_mojang(mojang_path: &Path) -> Vec<PathBuf> {
    let mut results = Vec::new();
    let prefixes = vec![
        "a&s",
        "actions & st",
        "actions&st",
        "a&sforrtx",
        "actions & stuff enhanced",
        "actions & stuff rtx",
    ];

    // Packs this tool installs are named after the source pack plus the suffix
    // below. In Marketplace mode the source is the premium_cache folder, whose
    // name is an opaque id such as "AU7QHn5iDa0=", so the prefixes above never
    // match and the patcher could not recognise its own output. Matching the
    // suffix catches those regardless of how the source folder was named.
    const PATCHED_SUFFIX: &str = "_rtx_patched";

    let check_dir_and_collect = |dir_path: &Path, results: &mut Vec<PathBuf>| {
        if let Ok(entries) = std::fs::read_dir(dir_path) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    if let Some(name) = entry.file_name().to_str() {
                        let lower_name = name.to_lowercase();
                        // * Copies Minecraft makes (e.g. into a world) keep the
                        // manifest but not the folder name, so check both.
                        let matches = prefixes.iter().any(|prefix| lower_name.starts_with(prefix))
                            || lower_name.ends_with(PATCHED_SUFFIX)
                            || is_rtx_pack_by_manifest(&entry.path());
                        if matches {
                            results.push(entry.path());
                        }
                    }
                }
            }
        }
    };

    check_dir_and_collect(&mojang_path.join("resource_packs"), &mut results);
    check_dir_and_collect(
        &mojang_path.join("development_resource_packs"),
        &mut results,
    );

    let worlds_dir = mojang_path.join("minecraftWorlds");
    if worlds_dir.exists() {
        if let Ok(world_entries) = std::fs::read_dir(worlds_dir) {
            for world_entry in world_entries.flatten() {
                if world_entry.path().is_dir() {
                    check_dir_and_collect(&world_entry.path().join("resource_packs"), &mut results);
                }
            }
        }
    }

    results
}

// Helper: count files and folders recursively
pub fn get_folder_stats(dir: &Path) -> (usize, usize) {
    let mut files = 0;
    let mut dirs = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs += 1;
                let (f, d) = get_folder_stats(&path);
                files += f;
                dirs += d;
            } else if path.is_file() {
                files += 1;
            }
        }
    }
    (files, dirs)
}

#[derive(serde::Serialize)]
pub struct MarketplaceCandidate {
    pub path: String,
    pub version: String,
    /// Version taken from the pack's own name only; None when the name carries none.
    pub name_version: Option<String>,
    pub folder_name: String,
    pub files_count: usize,
    pub dirs_count: usize,
    pub logo_hash: String,
    /// manifest.json header version (pack revision), see `get_manifest_version`.
    pub manifest_version: Option<String>,
    pub score: i32,
}

#[derive(serde::Serialize)]
pub struct OptionsFile {
    pub label: String,
    pub path: String,
}

pub fn find_files_to_clean(
    dir: &Path,
    files_to_remove: &[&str],
    dirs_to_remove: &[&str],
    files_deleted: &mut Vec<PathBuf>,
    dirs_deleted: &mut Vec<PathBuf>,
) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if dirs_to_remove.contains(&name) {
                        dirs_deleted.push(path);
                        continue;
                    }
                }
                find_files_to_clean(
                    &path,
                    files_to_remove,
                    dirs_to_remove,
                    files_deleted,
                    dirs_deleted,
                );
            } else if path.is_file() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if files_to_remove.contains(&name) {
                        files_deleted.push(path);
                    }
                }
            }
        }
    }
}

pub fn resolve_asset_path(app: &tauri::AppHandle, path: &str) -> Result<PathBuf, String> {
    #[cfg(debug_assertions)]
    {
        if let Ok(current_dir) = std::env::current_dir() {
            let dev_path = current_dir.join(path);
            if dev_path.exists() {
                return Ok(dev_path);
            }
        }
    }

    let resource_dir = app
        .path()
        .resource_dir()
        .map_err(|e| format!("Failed to get resource dir: {}", e))?;
    Ok(resource_dir.join(path))
}

/// Per-user, per-Windows-account directory for local app state that must
/// never live inside the project/install directory: settings.json,
/// telemetry.json, last_hardware_ping.json. Using the OS app-data dir
/// (rather than the process's current working directory) means this can't
/// end up inside the git repo again, and each Windows user account
/// naturally gets its own copy instead of sharing one file.
pub fn user_data_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data directory: {}", e))?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create app data directory: {}", e))?;
    Ok(dir)
}

pub fn get_existing_dir(path_str: &str) -> Option<std::path::PathBuf> {
    let mut cleaned = path_str.replace('/', "\\");
    // Remove UNC prefix or double slashes
    if cleaned.starts_with(r"\\?\") {
        cleaned = cleaned[4..].to_string();
    } else if cleaned.starts_with(r"//?/") {
        cleaned = cleaned[4..].to_string();
    }

    let mut path = std::path::PathBuf::from(cleaned);
    while !path.exists() && path.parent().is_some() {
        path.pop();
    }
    if path.exists() && path.is_dir() {
        Some(path)
    } else {
        None
    }
}

pub struct EntryDescriptor {
    pub name: String,
    pub contents_offset: u32,
    pub contents_len: u32,
}

/// Rejects entry names that would escape the intended extraction directory
/// (e.g. "..\\..\\evil.dll" or an absolute/drive-rooted path) before they're
/// joined onto a base path and written to disk.
pub fn is_safe_relative_entry(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let path = Path::new(name);
    if path.is_absolute() {
        return false;
    }
    !path.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::Prefix(_)
        )
    })
}

pub fn deserialize_brarchive(data: &[u8]) -> Result<HashMap<String, Vec<u8>>, String> {
    if data.len() < 16 {
        return Err("Data too short to contain header".to_string());
    }

    let magic = u64::from_le_bytes(data[0..8].try_into().unwrap());
    let entries = u32::from_le_bytes(data[8..12].try_into().unwrap());
    let version = u32::from_le_bytes(data[12..16].try_into().unwrap());

    if magic != 0x267052A0B125277D {
        return Err(format!(
            "Magic Mismatch: expected 0x267052A0B125277D, got 0x{:X}",
            magic
        ));
    }

    if version != 1 {
        return Err(format!("Unsupported Version: {}", version));
    }

    let mut offset = 16;
    let mut descriptors = Vec::new();

    for _ in 0..entries {
        if offset >= data.len() {
            return Err("Unexpected EOF while reading descriptors".to_string());
        }

        let name_len = data[offset] as usize;
        offset += 1;

        if name_len > 247 {
            return Err(format!("Entry Name too long in read: {}", name_len));
        }

        if offset + 247 + 8 > data.len() {
            return Err("Unexpected EOF while reading entry name padding or bounds".to_string());
        }

        let name_bytes = &data[offset..offset + name_len];
        // Clean null bytes if any
        let clean_name_bytes: Vec<u8> = name_bytes.iter().cloned().filter(|&b| b != 0).collect();
        let name = String::from_utf8(clean_name_bytes)
            .map_err(|e| format!("Invalid UTF-8 in entry name: {}", e))?;

        // Skip the rest of the 247 bytes padded array
        offset += 247;

        let contents_offset = u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
        let contents_len = u32::from_le_bytes(data[offset + 4..offset + 8].try_into().unwrap());
        offset += 8;

        descriptors.push(EntryDescriptor {
            name,
            contents_offset,
            contents_len,
        });
    }

    let contents_start_offset = offset;
    let mut entry_map = HashMap::new();

    for entry in descriptors {
        let start = contents_start_offset + entry.contents_offset as usize;
        let end = start + entry.contents_len as usize;

        if end > data.len() {
            return Err(format!(
                "Offset out of bounds reading content for {}",
                entry.name
            ));
        }

        entry_map.insert(entry.name, data[start..end].to_vec());
    }

    Ok(entry_map)
}

pub fn find_brarchive_dirs(dir: &Path, results: &mut Vec<PathBuf>) -> Result<(), String> {
    if dir.is_dir() {
        for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) == Some("__brarchive") {
                    results.push(path);
                } else {
                    find_brarchive_dirs(&path, results)?;
                }
            }
        }
    }
    Ok(())
}

pub fn collect_brarchive_files(current: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    if current.is_dir() {
        for entry in std::fs::read_dir(current).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            collect_brarchive_files(&path, files)?;
        }
    } else if current.is_file() {
        if current.extension().and_then(|e| e.to_str()) == Some("brarchive") {
            files.push(current.to_path_buf());
        }
    }
    Ok(())
}

pub fn remove_brarchive_pointers(
    dir: &Path,
    exclude: &std::collections::HashSet<PathBuf>,
) -> Result<(), String> {
    if dir.is_dir() {
        for entry in std::fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            if path.is_dir() {
                remove_brarchive_pointers(&path, exclude)?;
            } else if path.is_file() {
                if path.extension().and_then(|e| e.to_str()) == Some("brarchive")
                    && !exclude.contains(&path)
                {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
    Ok(())
}

pub fn extract_brarchives_in_workspace_impl(
    app: Option<&tauri::AppHandle>,
    workspace: &Path,
    container: &str,
) -> Result<bool, String> {
    let mut brarchive_dirs = Vec::new();
    find_brarchive_dirs(workspace, &mut brarchive_dirs)?;

    if brarchive_dirs.is_empty() {
        return Ok(false);
    }

    if let Some(app_handle) = app {
        emit_msg(
            app_handle,
            container,
            &log_msg!("log.backend.brarchive.scanning", path = format!("{:?}", workspace)),
            "info",
        );
        emit_msg(
            app_handle,
            container,
            &log_msg!("log.backend.brarchive.foundDirs", count = brarchive_dirs.len()),
            "info",
        );
    }

    let mut brarchives_found = 0;
    let mut extracted_files = 0;
    let mut skipped_placeholders = 0;
    let mut skipped_errors = 0;
    // Any .brarchive file that failed to deserialize is left exactly where it
    // is — see the cleanup loop below for why: it must NOT get swept up by
    // the generic "remove every .brarchive now that everything's been
    // extracted" cleanup, or its content is gone for good (not extracted,
    // and not preserved in its original form either).
    let mut failed_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for brarchive_root in &brarchive_dirs {
        let pack_context = brarchive_root
            .parent()
            .ok_or("No parent for __brarchive folder")?;

        let mut files_to_extract = Vec::new();
        collect_brarchive_files(brarchive_root, &mut files_to_extract)?;
        files_to_extract.sort();

        for brarchive_path in files_to_extract {
            brarchives_found += 1;
            let rel_to_brarchive_root = brarchive_path
                .strip_prefix(brarchive_root)
                .map_err(|e| e.to_string())?;

            let file_name_str = rel_to_brarchive_root.to_string_lossy();
            if !file_name_str.ends_with(".brarchive") {
                continue;
            }
            let target_rel_str = &file_name_str[..file_name_str.len() - 10]; // strip ".brarchive"
            let extract_dir = pack_context.join(target_rel_str);

            if let Some(app_handle) = app {
                emit_msg(
                    app_handle,
                    container,
                    &log_msg!("log.backend.brarchive.found", name = &file_name_str),
                    "info",
                );
            }

            let mut data = Vec::new();
            let mut file = File::open(&brarchive_path)
                .map_err(|e| format!("Failed to open {}: {}", brarchive_path.display(), e))?;
            file.read_to_end(&mut data)
                .map_err(|e| format!("Failed to read {}: {}", brarchive_path.display(), e))?;

            if data.len() <= 16 {
                skipped_placeholders += 1;
                if let Some(app_handle) = app {
                    emit_msg(
                        app_handle,
                        container,
                        &log_msg!("log.backend.brarchive.skippedPlaceholder"),
                        "info",
                    );
                }
                continue;
            }

            // A single unexpected/malformed .brarchive entry (e.g. a subpack that
            // ships a differently-versioned or already-processed archive) used to
            // abort the ENTIRE extraction pass here, which in turn failed the whole
            // patch-creation run over one file. Skip and log it instead, so the rest
            // of the workspace still gets extracted normally.
            let entry_map = match deserialize_brarchive(&data) {
                Ok(map) => map,
                Err(e) => {
                    skipped_errors += 1;
                    failed_paths.insert(brarchive_path.clone());
                    if let Some(app_handle) = app {
                        emit_msg(
                            app_handle,
                            container,
                            &log_msg!(
                                "log.backend.brarchive.skippedUnreadable",
                                path = brarchive_path.display(),
                                error = &e
                            ),
                            "warning",
                        );
                    }
                    continue;
                }
            };

            std::fs::create_dir_all(&extract_dir).map_err(|e| {
                format!(
                    "Failed to create extract dir {}: {}",
                    extract_dir.display(),
                    e
                )
            })?;

            for (entry_name, content) in entry_map {
                if !is_safe_relative_entry(&entry_name) {
                    if let Some(app_handle) = app {
                        emit_msg(
                            app_handle,
                            container,
                            &log_msg!("log.backend.brarchive.skippedUnsafe", name = &entry_name),
                            "warning",
                        );
                    }
                    continue;
                }
                let out_file = extract_dir.join(&entry_name);
                if content.is_empty() {
                    skipped_placeholders += 1;
                    continue;
                }

                extracted_files += 1;
                if let Some(parent) = out_file.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "Failed to create parent dir for {}: {}",
                            out_file.display(),
                            e
                        )
                    })?;
                }

                let mut out_f = File::create(&out_file).map_err(|e| {
                    format!("Failed to create output file {}: {}", out_file.display(), e)
                })?;
                out_f
                    .write_all(&content)
                    .map_err(|e| format!("Failed to write to {}: {}", out_file.display(), e))?;
            }
        }
    }

    // Remove __brarchive directories now that their contents are extracted —
    // but only the individual .brarchive files that actually deserialized
    // successfully. A container that failed above (see failed_paths) is left
    // on disk untouched: it was never extracted, so deleting it here would
    // destroy the only remaining copy of that content for good.
    for brarchive_root in &brarchive_dirs {
        let mut files_in_root = Vec::new();
        if collect_brarchive_files(brarchive_root, &mut files_in_root).is_err() {
            continue;
        }

        let mut any_failed_remaining = false;
        for file_path in &files_in_root {
            if failed_paths.contains(file_path) {
                any_failed_remaining = true;
                continue;
            }
            let _ = std::fs::remove_file(file_path);
        }

        if any_failed_remaining {
            if let Some(app_handle) = app {
                emit_msg(
                    app_handle,
                    container,
                    &log_msg!(
                        "log.backend.brarchive.keptRaw",
                        count = files_in_root.iter().filter(|p| failed_paths.contains(*p)).count(),
                        name = format!("{:?}", brarchive_root.file_name().unwrap_or_default())
                    ),
                    "warning",
                );
            }
            // Leave brarchive_root itself in place. Successfully-extracted
            // files inside it were already removed above; only the
            // unreadable ones (and now-empty parent dirs, harmlessly) remain.
            continue;
        }

        if let Some(app_handle) = app {
            if let Some(dir_name) = brarchive_root.file_name() {
                emit_msg(
                    app_handle,
                    container,
                    &log_msg!("log.backend.brarchive.cleaning", name = format!("{:?}", dir_name)),
                    "info",
                );
            }
        }
        let _ = robust_cleanup(brarchive_root);
    }

    // Remove loose .brarchive pointer files in the workspace, except the ones
    // that failed to extract above (same reasoning as the loop just above).
    remove_brarchive_pointers(workspace, &failed_paths)?;

    if let Some(app_handle) = app {
        let summary = if skipped_errors > 0 {
            log_msg!(
                "log.backend.brarchive.doneWithErrors",
                files = extracted_files,
                archives = brarchives_found,
                placeholders = skipped_placeholders,
                unreadable = skipped_errors
            )
        } else {
            log_msg!(
                "log.backend.brarchive.done",
                files = extracted_files,
                archives = brarchives_found,
                placeholders = skipped_placeholders
            )
        };
        emit_msg(app_handle, container, &summary, if skipped_errors > 0 { "warning" } else { "success" });
    }

    Ok(true)
}

pub fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    std::fs::create_dir_all(&dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_all(entry.path(), dst.as_ref().join(entry.file_name()))?;
        } else {
            std::fs::copy(entry.path(), dst.as_ref().join(entry.file_name()))?;
        }
    }
    Ok(())
}

pub fn get_project_root(app: &tauri::AppHandle) -> PathBuf {
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("src-tauri").exists() {
            return cwd;
        }
        if cwd.file_name().and_then(|n| n.to_str()) == Some("src-tauri") {
            if let Some(parent) = cwd.parent() {
                return parent.to_path_buf();
            }
        }
    }
    if let Ok(resource_dir) = app.path().resource_dir() {
        let mut root = resource_dir.clone();
        if root.file_name().and_then(|n| n.to_str()) == Some("src-tauri") {
            root.pop();
            return root;
        }
        while root.parent().is_some() {
            if root.join("src-tauri").exists() {
                return root;
            }
            root.pop();
        }
        return resource_dir;
    }
    PathBuf::new()
}

#[derive(serde::Serialize)]
pub struct PatchStats {
    pub files: usize,
    pub dirs: usize,
    pub logo_hash: String,
    pub has_lang_file: bool,
    /// Revision of the pack the patch is built from; stored as
    /// validation.manifest_version in patch_config.json.
    pub manifest_version: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_manifest_revision() {
        let dir = std::env::temp_dir().join(format!("asrtx_manifest_rev_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let m = dir.join("manifest.json");
        std::fs::write(&m, r#"{"header":{"uuid":"x","version":"1.1.66"}}"#).unwrap();
        assert_eq!(get_manifest_version(&dir).as_deref(), Some("1.1.66"));
        std::fs::write(&m, r#"{"header":{"uuid":"x","version":[1,1,65]}}"#).unwrap();
        assert_eq!(get_manifest_version(&dir).as_deref(), Some("1.1.65"));
        std::fs::write(&m, r#"{"header":{"uuid":"x"}}"#).unwrap();
        assert_eq!(get_manifest_version(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cleaner_knows_rtx_packs_by_manifest_but_spares_plain_ans() {
        let dir = std::env::temp_dir().join(format!("asrtx_rtx_by_manifest_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("texts")).unwrap();
        let m = dir.join("manifest.json");
        let lang = dir.join("texts").join("en_US.lang");

        std::fs::write(&m, format!(r#"{{"header":{{"uuid":"{}","name":"x"}}}}"#, RTX_PACK_UUID)).unwrap();
        assert!(is_rtx_pack_by_manifest(&dir));

        std::fs::write(&m, format!(r#"{{"header":{{"uuid":"{}","name":"pack.name"}}}}"#, ANS_MARKETPLACE_UUID)).unwrap();
        std::fs::write(&lang, "pack.name=§eActions & Stuff §dRTX §b1.13.0\t#\n").unwrap();
        assert!(is_rtx_pack_by_manifest(&dir));
        std::fs::write(&lang, "pack.name=Actions & Stuff\t#\n").unwrap();
        assert!(!is_rtx_pack_by_manifest(&dir), "plain A&S copy must not be cleaned");

        std::fs::write(&m, r#"{"header":{"uuid":"00000000-0000-0000-0000-000000000000","name":"RTX"}}"#).unwrap();
        assert!(!is_rtx_pack_by_manifest(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pack_versions_compare_without_prefix_or_trailing_zeros() {
        assert_eq!(normalize_pack_version("v1.11.1"), "1.11.1");
        assert_eq!(normalize_pack_version("1.11.0"), normalize_pack_version("v1.11"));
        assert_ne!(normalize_pack_version("1.11"), normalize_pack_version("1.11.1"));
        assert_eq!(normalize_pack_version("1.10"), "1.10");
    }

    #[test]
    fn pack_name_version_ignores_the_manifest() {
        let dir = std::env::temp_dir().join(format!("asrtx_name_version_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("texts")).unwrap();
        std::fs::write(dir.join("manifest.json"), r#"{"header":{"version":[9,9,9]}}"#).unwrap();
        assert_eq!(get_pack_name_version(&dir), None);
        std::fs::write(dir.join("texts/en_US.lang"), "pack.name=Actions & Stuff 1.12\n").unwrap();
        assert_eq!(get_pack_name_version(&dir).as_deref(), Some("1.12"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod stored_zip_tests {
    use super::*;
    use sha2::{Digest, Sha256};

    // Builds the same tree as the zip 4.6.1 reference this hash came from
    // (non-ASCII and emoji names, an empty file, a 70 KB file, mixed case).
    fn golden_tree(root: &Path) {
        let w = |rel: &str, data: &[u8]| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, data).unwrap();
        };
        w("manifest.json", b"{\"format_version\":2}\n");
        w("a/empty.txt", b"");
        w("a/B.lang", b"pack.name=Actions & Stuff 1.11\n");
        w("a/a.txt", b"z");
        w("\u{c4}pfel/\u{fc}.txt", "gr\u{fc}n".as_bytes());
        w("a/\u{1f600}.txt", b"smile");
        let big: Vec<u8> = (0..70000u32).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        w("textures/blocks/big.bin", &big);
    }

    #[test]
    fn pack_folder_matches_zip_4_6_1_bytes() {
        let dir = std::env::temp_dir().join(format!("rtx-zip-golden-{}", uuid::Uuid::new_v4()));
        let src = dir.join("src");
        golden_tree(&src);
        let out = dir.join("out.zip");
        pack_folder_impl(None, &src, &out, "test", &[]).unwrap();
        let hash: String = Sha256::digest(std::fs::read(&out).unwrap())
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        let _ = std::fs::remove_dir_all(&dir);
        // Changing this hash breaks every published patch and the Web Patcher.
        assert_eq!(hash, "9ffee212e413021319bbc982bc580af12e59e0e4daee759d7e11ff5f7cfa984b");
    }

    // One-off check against a real pack: RTX_ZIP_CHECK_DIR=<folder>
    // RTX_ZIP_CHECK_OUT=<file> cargo test -- --ignored, then compare the file
    // with a zip 4.6.1 build.
    #[test]
    #[ignore]
    fn pack_real_folder() {
        let dir = std::env::var("RTX_ZIP_CHECK_DIR").unwrap();
        let out = std::env::var("RTX_ZIP_CHECK_OUT").unwrap();
        pack_folder_impl(None, Path::new(&dir), Path::new(&out), "test", &[]).unwrap();
    }
}
