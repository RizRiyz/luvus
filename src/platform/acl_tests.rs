use super::*;

fn add_acl(path: &Path, rule: &str) {
    let status = std::process::Command::new("/bin/chmod")
        .args(["+a", rule])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "chmod +a {rule}");
}

#[test]
fn private_files_shed_an_inherited_acl_and_refuse_one_added_later() {
    let dir = std::env::temp_dir().join(format!(
        "luvus-acl-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    add_acl(&dir, "everyone allow read,file_inherit");
    // The folder really passes its entry on to an ordinary new file.
    let plain = std::fs::File::create(dir.join("plain")).unwrap();
    assert_eq!(acl::has_entries(&plain), Some(true));
    assert!(!opened_file_is_user_private(&plain));

    let path = dir.join("secret");
    let file = create_private_file(&path).expect("inherited entry is stripped");
    assert_eq!(acl::has_entries(&file), Some(false));
    assert!(opened_file_is_user_private(&file));

    add_acl(&path, "everyone allow read");
    let reopened = std::fs::File::open(&path).unwrap();
    assert!(!opened_file_is_user_private(&reopened));
    std::fs::remove_dir_all(&dir).unwrap();
}
