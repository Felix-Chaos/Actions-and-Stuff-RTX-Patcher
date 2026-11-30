pub mod commands;
// * Optional and not part of this repository: build.rs sets has_encrypt when
// * src/private/encrypt.rs exists. Dev builds only.
#[cfg(all(debug_assertions, has_encrypt))]
#[path = "private/encrypt.rs"]
pub mod encrypt;
pub mod logmsg;
pub mod packguard;
pub mod patches;
pub mod renamer;
pub mod telemetry;
pub mod utils;
use commands::*;
use packguard::*;
use patches::*;
use telemetry::*;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            greet,
            get_patch_configs,
            scan_marketplace_packs,
            detect_pack_version,
            run_xdelta_patch,
            install_mcpack,
            delete_folders,
            get_options_paths,
            read_options,
            write_options,
            pack_folder,
            extract_archive,
            normalize_extracted_pack,
            move_marketplace_folders,
            restore_marketplace_folders,
            get_cleanable_packs,
            select_directory,
            select_file,
            extract_brarchives_in_workspace,
            run_brarchive_tool,
            generate_xdelta_patch,
            open_in_explorer,
            open_project_dir,
            get_default_paths,
            update_app_version,
            run_release_build,
            get_app_version,
            check_build_exists,
            is_dev_build,
            open_url,
            write_text_file,
            calculate_patch_stats,
            inject_custom_manifest_to_target,
            fetch_motd,
            submit_bug_report,
            prepare_patch_target,
            patch_encryption_available,
            build_patch_target_archives,
            encrypt_patch_target,
            replace_bundled_patch,
            set_manifest_identity,
            get_patch_versions,
            save_patch_versions,
            load_settings,
            save_settings,
            get_telemetry_state,
            set_telemetry_consent,
            open_diagnostics_folder,
            collect_hardware_info,
            submit_hardware_ping,
            telemetry_delete_my_data,
            telemetry_export_my_data,
            collect_driver_events,
            prepare_content_log,
            fetch_patch_index,
            ensure_patch_downloaded,
            prune_patch_cache,
            list_cached_patches,
            delete_cached_patch,
            clear_patch_cache,
            publish_patch_to_library,
            check_installed_packs,
            remove_installed_pack,
            list_pack_backups,
            delete_pack_backup,
            restore_pack_backup,
            set_installed_packs_locked
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
