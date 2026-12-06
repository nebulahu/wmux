//! Re-exports the zero-dependency GitHub Release update checker and self-updater from `wmux-cli`.

pub use wmux_cli::self_update::{
    GITHUB_REPO_NAME, GITHUB_REPO_OWNER, LATEST_RELEASE_PAGE_URL, ReleaseUpdateInfo,
    SelfUpdateReport, check_latest_github_release, cleanup_stale_update_artifacts,
    is_newer_version, parse_github_latest_release, parse_sha256_sidecar, parse_stable_semver,
    perform_self_update, relaunch_updated_gui,
};
