/// Managed sync additionally reserves its protocol directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileSelector;

impl FileSelector {
    pub fn should_sync(&self, path: &str) -> bool {
        !Self::reserved(path) && crate::file_selector::FileSelector.should_sync(path)
    }
    pub fn should_descend(&self, path: &str) -> bool {
        !Self::reserved(path) && crate::file_selector::FileSelector.should_descend(path)
    }
    fn reserved(path: &str) -> bool {
        path.trim_start_matches(['/', '\\'])
            .split(['/', '\\'])
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(".qiwo-managed-v2"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_sync_custom_yaml() {
        let fs = FileSelector;
        assert!(fs.should_sync("default.custom.yaml"));
        assert!(fs.should_sync("weasel.custom.yaml"));
    }

    /// Distributed data ships with the installer into Rime's shared data
    /// directory; syncing it would push ~44 MB per device to the user's WebDAV
    /// server and duplicate what every device already has.
    #[test]
    fn test_exclude_distributed_schema_and_dictionary_data() {
        let fs = FileSelector;
        assert!(!fs.should_sync("rime_frost.schema.yaml"));
        assert!(!fs.should_sync("rime_frost.dict.yaml"));
        assert!(!fs.should_sync("cn_dicts/base.dict.yaml"));
        assert!(!fs.should_sync("cn_dicts_cell/composite.dict.yaml"));
        assert!(!fs.should_sync("opencc/s2t.json"));
        assert!(!fs.should_sync("opencc/emoji.json"));
        assert!(!fs.should_sync("lua/corrector.lua"));
        assert!(!fs.should_sync("symbols.yaml"));
        assert!(!fs.should_sync("essay.txt"));
        assert!(!fs.should_sync("default.yaml"));
    }

    /// Rime's supported customisation entry point still syncs, so a user who
    /// patches a schema or a dictionary through `*.custom.yaml` keeps it.
    #[test]
    fn test_should_sync_exact_files() {
        let fs = FileSelector;
        assert!(fs.should_sync("custom_phrase.txt"));
        assert!(fs.should_sync("qiwo_fuzzy_enabled.yaml"));
        assert!(fs.should_sync("rime_frost.custom.yaml"));
        assert!(fs.should_sync("symbols.custom.yaml"));
    }

    #[test]
    fn test_should_sync_sync_dir() {
        let fs = FileSelector;
        // Rime sync_user_data() exports .userdb.txt files under sync/<device>/
        assert!(fs.should_sync("sync/my-device/rime_frost.userdb.txt"));
    }

    #[test]
    fn test_exclude_build() {
        let fs = FileSelector;
        assert!(!fs.should_sync("build/rime_frost.schema.yaml"));
    }

    #[test]
    fn test_exclude_bin() {
        let fs = FileSelector;
        assert!(!fs.should_sync("rime_frost.table.bin"));
        assert!(!fs.should_sync("rime_frost.reverse.bin"));
    }

    #[test]
    fn test_exclude_interrupted_download_staging_files() {
        let fs = FileSelector;
        assert!(!fs.should_sync(".default.custom.yaml.qiwo-part"));
        assert!(!fs.should_sync("sync/my-device/.rime_frost.userdb.txt.qiwo-part"));
    }

    #[test]
    fn test_exclude_userdb_dir() {
        let fs = FileSelector;
        assert!(!fs.should_sync("rime_frost.userdb/0001.sqlite3"));
    }

    #[test]
    fn test_exclude_qiwo_sync_state() {
        let fs = FileSelector;
        assert!(!fs.should_sync(".qiwo-sync/manifest.json"));
    }

    #[test]
    fn descends_only_into_directories_that_can_hold_synced_files() {
        let fs = FileSelector;
        // The scan root, and the one included directory tree.
        assert!(fs.should_descend(""));
        assert!(fs.should_descend("sync"));
        assert!(fs.should_descend("sync/windows-main"));
        assert!(fs.should_descend("sync\\android"));

        // Distributed data: only ever holds files should_sync() rejects.
        assert!(!fs.should_descend("cn_dicts"));
        assert!(!fs.should_descend("cn_dicts_cell"));
        assert!(!fs.should_descend("opencc"));
        assert!(!fs.should_descend("lua"));
        assert!(!fs.should_descend("lua/aux_code"));

        // Explicitly excluded, plus the LevelDB stores.
        assert!(!fs.should_descend("build"));
        assert!(!fs.should_descend(".git"));
        assert!(!fs.should_descend(".qiwo-sync"));
        assert!(!fs.should_descend(".qiwo-sync/backups"));
        assert!(!fs.should_descend("rime_frost.userdb"));
        assert!(!fs.should_descend("sync/android/rime_frost.userdb"));
    }

    /// Pruning must never skip a directory that holds a file we would sync.
    #[test]
    fn pruning_never_hides_a_syncable_file() {
        let fs = FileSelector;
        for path in [
            "sync/windows-main/rime_frost.userdb.txt",
            "sync/android/melt_eng.userdb.txt",
            "default.custom.yaml",
            "custom_phrase.txt",
        ] {
            assert!(fs.should_sync(path), "fixture {path} should sync");

            // Every ancestor directory must be reachable.
            let segments: Vec<&str> = path.split('/').collect();
            for depth in 0..segments.len() - 1 {
                let dir = segments[..=depth].join("/");
                assert!(
                    fs.should_descend(&dir),
                    "pruning at {dir} would hide {path}"
                );
            }
        }
    }
}
