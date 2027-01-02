#[cfg(test)]
mod tests {
    use super::{
        envelope_declares_room, forbidden_security_flag, retrieve_query,
        update_codex_config_file, HELP,
    };

    #[test]
    fn inbound_envelope_must_declare_the_subscribed_room() {
        let envelope = r#"{
            "id":"room-a",
            "payload":"hello",
            "next":[],
            "refs":[],
            "clock":1,
            "key":"author",
            "sig":"signature"
        }"#;
        assert!(envelope_declares_room(envelope, "room-a"));
        assert!(!envelope_declares_room(envelope, "room-b"));
        assert!(!envelope_declares_room("not-json", "room-a"));
    }

    #[test]
    fn cli_exposes_no_password_or_force_bypass() {
        assert!(HELP.contains("share-private"));
        assert!(!HELP.contains("--password"));
        assert!(!HELP.contains("--force"));
        assert!(!HELP.contains("unlock"));
        assert_eq!(
            forbidden_security_flag(&["publish-public".into(), "--password=secret".into()]),
            Some("--password=secret")
        );
        assert_eq!(
            forbidden_security_flag(&["export-car".into(), "--force".into()]),
            Some("--force")
        );
    }

    #[test]
    fn retrieve_query_skips_boolean_and_value_flags() {
        let args = vec![
            "retrieve".to_string(),
            "rust".to_string(),
            "--standalone".to_string(),
            "ownership".to_string(),
            "--budget".to_string(),
            "2000".to_string(),
            "--external".to_string(),
            "--kind".to_string(),
            "memory,decision".to_string(),
        ];
        assert_eq!(retrieve_query(&args), "rust ownership");
    }

    #[test]
    fn codex_config_gains_the_concierge_server_and_stays_idempotent() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("config.toml");
        // Pre-existing user settings must survive the merge untouched.
        std::fs::write(
            &path,
            "openai_base_url = \"https://example.invalid/v1\"\n\n[projects.'C:\\x']\ntrust_level = \"trusted\"\n",
        )
        .expect("seed config");
        let workdir = std::path::Path::new("C:\\store-parent");

        let changed = update_codex_config_file(&path, "C:\\bin\\concierge-plugin.exe", workdir)
            .expect("first write");
        assert!(changed, "a fresh config gains the entry");
        let doc: toml::Table =
            toml::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        assert!(
            doc.contains_key("openai_base_url") && doc.contains_key("projects"),
            "foreign keys survive"
        );
        let entry = doc["mcp_servers"]["concierge"].as_table().expect("entry");
        assert_eq!(
            entry["command"].as_str(),
            Some("C:\\bin\\concierge-plugin.exe")
        );
        assert_eq!(
            entry["args"]
                .as_array()
                .expect("args")
                .iter()
                .filter_map(|a| a.as_str())
                .collect::<Vec<_>>(),
            ["mcp", "serve", "--write"]
        );
        assert_eq!(
            entry["env"]["CONCIERGE_WORKDIR"].as_str(),
            Some("C:\\store-parent"),
            "the store pin rides along"
        );

        // The same binary again is a no-op; a different binary path refreshes.
        let again = update_codex_config_file(&path, "C:\\bin\\concierge-plugin.exe", workdir)
            .expect("second write");
        assert!(!again, "already connected");
        let moved = update_codex_config_file(&path, "D:\\moved\\concierge-plugin.exe", workdir)
            .expect("third write");
        assert!(moved, "a relocated binary updates the entry");
    }

    #[test]
    fn codex_config_refuses_to_clobber_invalid_toml() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "this is = not [ valid").expect("seed broken config");
        let before = std::fs::read_to_string(&path).expect("read");
        let result = update_codex_config_file(
            &path,
            "C:\\bin\\concierge-plugin.exe",
            std::path::Path::new("C:\\store-parent"),
        );
        assert!(result.is_err(), "invalid TOML is refused, not overwritten");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            before,
            "the broken file is left exactly as found"
        );
    }
}
