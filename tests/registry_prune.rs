//! Every registry write drops rows whose folder is gone, and keeps rows on
//! an external volume that is not mounted. Its own test binary: it points
//! HOME at a scratch directory for the whole process.

#[test]
fn writes_drop_rows_for_missing_folders_but_not_unmounted_volumes() {
    let base = std::env::temp_dir().join(format!("glx-registry-prune-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    let lex = home.join(".lex");
    std::fs::create_dir_all(&lex).unwrap();
    // SAFETY: this test binary has one test, so nothing else reads HOME.
    unsafe { std::env::set_var("HOME", &home) };

    let here = base.join("here");
    let other = base.join("other");
    std::fs::create_dir_all(&here).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let here_key = here.canonicalize().unwrap().display().to_string();
    let other_key = other.canonicalize().unwrap().display().to_string();
    let gone = base.join("gone").display().to_string();
    let unmounted = format!("/Volumes/glx-no-such-volume-{}/repos/soul", std::process::id());
    let doc = serde_json::json!({ "repos": [
        { "path": other_key, "last_used": null },
        { "path": gone, "last_used": null },
        { "path": unmounted, "last_used": null },
    ]});
    std::fs::write(lex.join("repos.json"), doc.to_string()).unwrap();

    let paths = || -> Vec<String> {
        let text = std::fs::read_to_string(lex.join("repos.json")).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        doc["repos"].as_array().unwrap().iter().map(|e| e["path"].as_str().unwrap().to_string()).collect()
    };

    git_lex::registry_touch(&here);
    let rows = paths();
    assert!(rows.contains(&here_key), "{rows:?}");
    assert!(rows.contains(&other_key), "{rows:?}");
    assert!(rows.contains(&unmounted), "row on an unmounted volume was dropped: {rows:?}");
    assert!(!rows.contains(&gone), "row for a missing folder survived: {rows:?}");

    // A remove is a write too: a folder deleted since then goes with it.
    std::fs::remove_dir_all(&other).unwrap();
    assert!(git_lex::registry_remove(&here));
    let rows = paths();
    assert_eq!(rows, vec![unmounted.clone()]);

    let _ = std::fs::remove_dir_all(&base);
}
