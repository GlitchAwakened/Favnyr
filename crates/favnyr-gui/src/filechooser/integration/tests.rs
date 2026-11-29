use super::*;

fn setup() -> (crate::test_support::TestFolder, Preferences) {
    let folder = crate::test_support::TestFolder::new();
    let home = folder.0.join("config");
    let system = folder.0.join("system");
    fs::create_dir_all(system.join("xdg-desktop-portal")).unwrap();
    fs::write(system.join("xdg-desktop-portal/desktop01-portals.conf"),
        "# Desktop defaults\n[preferred]\ndefault=backend01\norg.freedesktop.impl.portal.ScreenCast=backend02\n").unwrap();
    let preferences = Preferences {
        config_home: home.clone(),
        search_dirs: vec![home.clone(), system],
        desktops: vec!["desktop01".into()],
        journal: home.join("favnyr/portal-activation.toml"),
        continues_search: false,
    };
    (folder, preferences)
}

#[test]
fn inherited_preferences_are_preserved_and_override_removed_on_disable() {
    let (_folder, p) = setup();
    let original = p.effective().unwrap().unwrap();
    assert_eq!(p.state().unwrap(), State::Available);
    p.change(true).unwrap();
    assert_eq!(p.state().unwrap(), State::Enabled);
    p.change(true).unwrap();
    let applied = read(&p.target().unwrap()).unwrap().unwrap();
    assert!(applied.starts_with(&original));
    assert_eq!(
        field(&applied, "preferred", INTERFACE)
            .unwrap()
            .value
            .as_deref(),
        Some("favnyr")
    );
    p.change(false).unwrap();
    assert!(!p.target().unwrap().exists());
    assert!(!p.journal.exists());
    assert_eq!(p.effective().unwrap(), Some(original));
}

#[test]
fn exact_user_content_is_restored_and_external_edits_are_never_overwritten() {
    let (_folder, p) = setup();
    let target = p.target().unwrap();
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let original = "# Keep formatting\r\n[preferred]\r\ndefault=backend01\r\norg.freedesktop.impl.portal.FileChooser=backend02;backend03;\r\n[other]\r\nvalue=1";
    fs::write(&target, original).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    p.change(true).unwrap();
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert_eq!(
        fs::metadata(&p.journal).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let applied = read(&target).unwrap().unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(p.change(false), Err(Error::Conflict)));
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    let changed = format!("{applied}\n# External edit\n");
    fs::write(&target, &changed).unwrap();
    assert!(matches!(p.change(false), Err(Error::Conflict)));
    assert_eq!(read(&target).unwrap().as_deref(), Some(changed.as_str()));
    assert!(matches!(p.change(true), Err(Error::Conflict)));
    fs::write(&target, applied).unwrap();
    p.change(false).unwrap();
    assert_eq!(read(&target).unwrap().as_deref(), Some(original));
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn journal_handles_interrupted_enable_and_interrupted_restore() {
    let (_folder, p) = setup();
    p.change(true).unwrap();
    let target = p.target().unwrap();
    fs::remove_file(&target).unwrap();
    // A journal with the original file still in place can be retried or undone.
    assert_eq!(p.state().unwrap(), State::Available);
    p.change(true).unwrap();
    let journal = read(&p.journal).unwrap().unwrap();
    p.change(false).unwrap();
    fs::write(&p.journal, journal).unwrap();
    p.change(false).unwrap();
    assert!(!p.journal.exists());
    assert!(!target.exists());
}

#[test]
fn desktop_precedence_and_separate_activation_records_are_kept() {
    let (_folder, mut p) = setup();
    fs::create_dir_all(p.config_home.join("xdg-desktop-portal")).unwrap();
    let generic = p.config_home.join("xdg-desktop-portal/portals.conf");
    fs::write(&generic, "[preferred]\ndefault=backend03\n").unwrap();
    p.change(true).unwrap();
    assert!(
        read(&p.target().unwrap())
            .unwrap()
            .unwrap()
            .contains("default=backend03")
    );
    p.desktops = vec!["desktop02".into()];
    p.change(true).unwrap();
    assert_eq!(p.records().unwrap().len(), 2);
    p.change(false).unwrap();
    p.desktops = vec!["desktop01".into()];
    assert_eq!(p.state().unwrap(), State::Enabled);
    p.change(false).unwrap();
    assert_eq!(
        read(&generic).unwrap().as_deref(),
        Some("[preferred]\ndefault=backend03\n")
    );
}

/// A portal that carries its search past a file it cannot answer from only
/// needs the preference itself, under a name every session reads.
#[test]
fn a_continuing_search_gets_one_generic_file_and_leaves_the_desktop_alone() {
    let (_folder, mut p) = setup();
    p.continues_search = true;
    let generic = p.config_home.join("xdg-desktop-portal/portals.conf");
    assert_eq!(p.target().unwrap(), generic);

    let desktop = p.search_dirs[1].join("xdg-desktop-portal/desktop01-portals.conf");
    let untouched = read(&desktop).unwrap().unwrap();
    p.change(true).unwrap();
    assert_eq!(p.state().unwrap(), State::Enabled);
    assert_eq!(
        read(&generic).unwrap().as_deref(),
        Some("[preferred]\norg.freedesktop.impl.portal.FileChooser=favnyr\n")
    );
    assert_eq!(read(&desktop).unwrap().as_deref(), Some(untouched.as_str()));

    // One file answers for every session, so switching desktop changes
    // nothing: the activation is no longer tied to a name.
    p.desktops = vec!["desktop02".into()];
    assert_eq!(p.state().unwrap(), State::Enabled);
    assert_eq!(p.records().unwrap().len(), 1);
    p.change(false).unwrap();
    assert!(!generic.exists());
    assert!(!p.journal.exists());
}

/// With nothing to carry over, the preference still stands on its own.
#[test]
fn a_session_without_any_configuration_can_still_be_pointed_at_favnyr() {
    let (_folder, mut p) = setup();
    fs::remove_file(p.search_dirs[1].join("xdg-desktop-portal/desktop01-portals.conf")).unwrap();
    assert!(p.effective().unwrap().is_none());
    // Carrying a configuration over needs one to exist.
    assert!(matches!(p.state(), Err(Error::Unsupported)));
    p.continues_search = true;
    assert_eq!(p.state().unwrap(), State::Available);
    p.change(true).unwrap();
    assert_eq!(p.state().unwrap(), State::Enabled);
    p.change(false).unwrap();
    assert_eq!(p.state().unwrap(), State::Available);
}

/// A copy written before the portal learned to carry on is undone by the
/// activation that replaces it, leaving one file instead of two.
#[test]
fn an_earlier_copy_is_restored_when_the_single_preference_takes_over() {
    let (_folder, mut p) = setup();
    p.change(true).unwrap();
    let copy = p
        .config_home
        .join("xdg-desktop-portal/desktop01-portals.conf");
    assert!(copy.exists());

    p.continues_search = true;
    p.change(true).unwrap();
    assert!(!copy.exists(), "the desktop-named copy is given back");
    let records = p.records().unwrap();
    assert_eq!(records.len(), 1);
    assert!(records.contains_key("portals.conf"));
    assert_eq!(p.state().unwrap(), State::Enabled);
    p.change(false).unwrap();
    assert!(!p.journal.exists());
}

#[test]
fn managed_or_ambiguous_configuration_requires_manual_resolution() {
    let (_folder, p) = setup();
    let target = p.target().unwrap();
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(
        p.search_dirs[1].join("xdg-desktop-portal/desktop01-portals.conf"),
        &target,
    )
    .unwrap();
    assert!(matches!(p.change(true), Err(Error::Conflict)));
    fs::remove_file(&target).unwrap();
    fs::write(
        &target,
        "[preferred]\ndefault=backend01\ndefault=backend02\n",
    )
    .unwrap();
    assert!(matches!(p.change(true), Err(Error::Unsupported)));
    fs::write(
        &target,
        "[preferred]\norg.freedesktop.impl.portal.FileChooser=favnyr\n",
    )
    .unwrap();
    assert_eq!(p.state().unwrap(), State::External);
    assert!(matches!(p.change(false), Err(Error::Conflict)));
    fs::write(&target, "[preferred]\ndefault=favnyr\n").unwrap();
    assert_eq!(p.state().unwrap(), State::External);
    fs::write(
        &target,
        "[preferred]\ndefault=favnyr\norg.freedesktop.impl.portal.FileChooser=none\n",
    )
    .unwrap();
    assert_eq!(p.state().unwrap(), State::Available);
}
