use super::*;
use crate::manifest::{host_arch, host_os, PackagePanelUi};
use crate::store::{sha256_file, InstallSource, ModuleStore};
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

const ENTRY: &str = "panel-ui/index.js";
const SOURCE: &str = "id = 'demo.ui'\nname = 'Demo'\n";

struct Fixture {
    root: PathBuf,
    options: PackOptions,
    binary: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "panel-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let root = std::env::temp_dir().join(&name);
        fs::create_dir(&root).unwrap();
        let crate_dir = root.join("crates/demo");
        fs::create_dir_all(&crate_dir).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers=['crates/demo']\n[workspace.package]\nversion='1.0.0'\n",
        )
        .unwrap();
        fs::write(
            crate_dir.join("Cargo.toml"),
            format!("[package]\nname='{name}'\nversion.workspace=true\n"),
        )
        .unwrap();
        fs::write(crate_dir.join("module.toml"), SOURCE).unwrap();
        let binary = release_bin_path(&root, &name);
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::File::create_new(&binary).unwrap();
        fs::write(&binary, b"binary fixture").unwrap();
        let options = PackOptions {
            crate_dir,
            out_dir: root.join("out"),
            os: host_os().into(),
            arch: host_arch().into(),
            build: false,
        };
        Self {
            root,
            options,
            binary,
        }
    }

    fn write(&self, file: &str, bytes: &[u8]) {
        let path = self.root.join("panel-ui/dist").join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn pack(&self) -> PackOutput {
        pack_crate(&self.options).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.binary);
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn chunked_panel_round_trips_archive_and_store() {
    let t = Fixture::new();
    t.write("index.js", b"import('./assets/view-X.js')");
    t.write("assets/view-X.js", b"export default 42");
    t.write("assets/fonts/ui.woff2", &[0, 255]);
    t.write("assets/theme.css", b".demo{}");
    t.write("logo.svg", b"<svg/>");
    for file in [
        "index.js.map",
        "assets/view-X.js.MAP",
        "assets/types.d.ts",
        ".vite/manifest.json",
        ".env",
        "debug.log",
    ] {
        t.write(file, b"not public");
    }
    // 无锁文件也必须能打包已有产物，build=false 不允许执行 npm。
    fs::write(t.root.join("panel-ui/package.json"), "{}").unwrap();
    let out = t.pack();
    let bundle = &out.manifest.panel_ui.as_ref().unwrap().bundle;
    assert_eq!(bundle, ENTRY);
    let expected = [
        "assets/fonts/ui.woff2",
        "assets/theme.css",
        "assets/view-X.js",
        "index.js",
        "logo.svg",
    ]
    .map(PathBuf::from);
    assert_eq!(
        validate_panel_assets(&out.package_dir, bundle).unwrap(),
        expected
    );
    let pkg = crate::archive::extract_tar_gz(&out.archive_path, &t.root.join("extract")).unwrap();
    let text = fs::read_to_string(pkg.join("module.toml")).unwrap();
    let wire: toml::Value = toml::from_str(&text).unwrap();
    let digests = wire["panel_assets"].as_table().unwrap();
    assert_eq!(digests.len(), expected.len());
    for path in &expected {
        let src = t.root.join("panel-ui/dist").join(path);
        assert_eq!(
            digests[path.to_str().unwrap()].as_str().unwrap(),
            sha256_file(&src).unwrap()
        );
        assert_eq!(
            fs::read(pkg.join("panel-ui").join(path)).unwrap(),
            fs::read(src).unwrap()
        );
    }
    assert!(!pkg.join("panel-ui/index.js.map").exists());
    assert!(!pkg.join("panel-ui/.vite").exists());
    let store = ModuleStore::new(t.root.join("store"));
    let rec = store
        .install_package(&pkg, InstallSource::upload("test.tar.gz"))
        .unwrap();
    let installed = store.version_dir(&rec.id, &rec.version);
    assert_eq!(
        validate_panel_assets(&installed, rec.panel_ui.as_ref().unwrap()).unwrap(),
        expected
    );
    assert!(validate_panel_assets(&installed, "bin/index.js").is_err());
}

#[test]
fn no_ui_remains_installable_and_declarations_require_dist() {
    let t = Fixture::new();
    let out = t.pack();
    assert!(out.manifest.panel_ui.is_none());
    let store = ModuleStore::new(t.root.join("store"));
    let rec = store
        .install_package(&out.package_dir, InstallSource::dir("demo"))
        .unwrap();
    assert!(rec.panel_ui.is_none());
    let manifest = t.options.crate_dir.join("module.toml");
    fs::write(
        &manifest,
        format!("{SOURCE}[panel_ui]\nbundle='web/ui/index.js'\nsdk_version='2'\n"),
    )
    .unwrap();
    assert!(pack_crate(&t.options).unwrap_err().contains("index.js"));
    t.write("chunk.js", b"chunk");
    assert!(pack_crate(&t.options).unwrap_err().contains("index.js"));
    t.write("index.js", b"bundle");
    let out = t.pack();
    let ui = out.manifest.panel_ui.unwrap();
    assert_eq!(ui.sdk_version, "2");
    assert_eq!(ui.bundle, "web/ui/index.js");
    assert_eq!(
        validate_panel_assets(&out.package_dir, &ui.bundle).unwrap(),
        [PathBuf::from("chunk.js"), PathBuf::from("index.js")]
    );
}

#[test]
fn missing_extra_tampered_or_malformed_assets_never_claim() {
    let t = Fixture::new();
    t.write("index.js", b"entry");
    t.write("sub/chunk.js", b"chunk");
    let pkg = t.pack().package_dir;
    let file = pkg.join("module.toml");
    let text = fs::read_to_string(&file).unwrap();
    let store = ModuleStore::new(t.root.join("store"));
    let reject = || {
        assert!(validate_panel_assets(&pkg, ENTRY).is_err());
        store
            .install_with_claim(&pkg, InstallSource::dir("test"), |_| {
                panic!("bad package claimed")
            })
            .unwrap_err();
        assert!(!store.root().exists());
    };
    for (name, original) in [(ENTRY, "entry"), ("panel-ui/sub/chunk.js", "chunk")] {
        let path = pkg.join(name);
        fs::write(&path, "tampered").unwrap();
        reject();
        fs::remove_file(&path).unwrap();
        reject();
        fs::write(&path, original).unwrap();
    }
    for extra in ["side.js", "index.js.map", "sub/hidden.json"] {
        let path = pkg.join("panel-ui").join(extra);
        fs::write(&path, "extra").unwrap();
        reject();
        fs::remove_file(path).unwrap();
    }
    let (manifest, hashes) = PackageManifest::parse_with_assets(&text).unwrap();
    let hashes = hashes.unwrap();
    for key in ["index.js", "sub/chunk.js"] {
        let mut bad = hashes.clone();
        bad.remove(key);
        fs::write(
            &file,
            manifest.clone().into_toml_with_assets(Some(bad)).unwrap(),
        )
        .unwrap();
        reject();
    }
    for append in [
        "\"../evil\" = 'abc'",
        "\"index.js\" = 'duplicate'",
        "extra = 123",
    ] {
        fs::write(&file, format!("{text}\n{append}\n")).unwrap();
        reject();
    }
    for path in [
        "index.js",
        "bin/index.js",
        "../ui/index.js",
        "panel-ui/../index.js",
        "panel-ui//index.js",
        "/ui/index.js",
        "panel-ui/./index.js",
        r"ui\index.js",
        "ui/other.js",
    ] {
        fs::write(&file, text.replace(ENTRY, path)).unwrap();
        assert!(validate_panel_assets(&pkg, path).is_err());
        reject();
    }
    fs::write(&file, text).unwrap();
    validate_panel_assets(&pkg, ENTRY).unwrap();
}

#[test]
fn changes_during_claim_do_not_replace_install_record() {
    let t = Fixture::new();
    t.write("index.js", b"entry");
    t.write("sub/chunk.js", b"chunk");
    let pkg = t.pack().package_dir;
    let store = ModuleStore::new(t.root.join("store"));
    let old = store
        .install_package(&pkg, InstallSource::dir("old"))
        .unwrap();
    let error = store
        .install_with_claim(&pkg, InstallSource::dir("new"), |_| {
            fs::write(pkg.join("panel-ui/sub/chunk.js"), "modified").unwrap();
            Ok(())
        })
        .unwrap_err();
    assert!(error.contains("sha256"), "{error}");
    assert_eq!(store.read_record(&old.id).as_ref(), Some(&old));
    validate_panel_assets(&store.version_dir(&old.id, &old.version), ENTRY).unwrap();
}

#[test]
fn frontend_build_is_explicit_locked_and_fail_closed() {
    let mut t = Fixture::new();
    let dir = t.root.join("panel-ui");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("package.json"), "{}").unwrap();
    assert!(pack_crate(&t.options)
        .unwrap_err()
        .contains("dist/index.js"));
    t.write("index.js", b"stale");
    t.options.build = true;
    // 构建依赖不全时即便有旧产物也要先失败，不启动 cargo 或 npm。
    assert!(pack_crate(&t.options).unwrap_err().contains("npm ci"));
    fs::write(dir.join("package-lock.json"), "{}").unwrap();
    let mut commands = Vec::new();
    panel::build_frontend(&dir, |cwd, args| {
        assert_eq!(cwd, dir);
        commands.push(args.join(" "));
        Ok(())
    })
    .unwrap();
    assert_eq!(commands.len(), 2);
    assert!(commands[0].starts_with("ci --ignore-scripts"));
    assert!(commands[1].starts_with("run build"));
    let error = panel::build_frontend(&dir, |_, args| {
        assert_eq!(args[0], "ci");
        Err("missing dependency".into())
    })
    .unwrap_err();
    assert_eq!(error, "missing dependency");
}

#[test]
fn never_select_an_unrelated_ancestor_panel() {
    let t = Fixture::new();
    t.write("index.js", b"unrelated");
    fs::write(t.root.join("panel-ui/package.json"), "{}").unwrap();
    let repo = &t.options.crate_dir;
    fs::create_dir(repo.join(".git")).unwrap();
    assert_eq!(find_workspace_root(repo).unwrap(), *repo);
    assert!(panel::prepare(repo, repo, None, true).unwrap().is_none());
}

#[test]
fn dedicated_directory_and_portable_asset_paths_are_required() {
    let t = Fixture::new();
    t.write("index.js", b"entry");
    let mut manifest = t.pack().manifest;
    manifest.targets[0].entry = "web/demo".into();
    manifest.panel_ui = Some(PackagePanelUi {
        bundle: "web/index.js".into(),
        sdk_version: "1".into(),
    });
    assert!(manifest.validate_package().is_err());
    for name in ["sub/CON.js", "sub/%2e%2e", "sub/asset#bad", "sub/child."] {
        t.write(name, b"bad");
        assert!(pack_crate(&t.options).is_err());
        fs::remove_file(t.root.join("panel-ui/dist").join(name)).unwrap();
    }
    let oversized = t.root.join("panel-ui/dist/large.bin");
    fs::File::create(&oversized)
        .unwrap()
        .set_len(256 * 1024 * 1024 + 1)
        .unwrap();
    assert!(pack_crate(&t.options).unwrap_err().contains("上限"));
}

#[cfg(unix)]
#[test]
fn links_are_rejected_at_each_level_even_when_filtered() {
    use std::os::unix::fs::symlink;
    let t = Fixture::new();
    t.write("index.js", b"entry");
    let pkg = t.pack().package_dir;
    let panel = t.root.join("panel-ui");
    for path in [
        panel.join("dist/sub"),
        panel.join("dist/ignored.map"),
        panel.join("package.json"),
        pkg.join("panel-ui/extra"),
    ] {
        symlink(&t.root, &path).unwrap();
        if path.starts_with(&pkg) {
            assert!(validate_panel_assets(&pkg, ENTRY).is_err());
        } else {
            assert!(pack_crate(&t.options).is_err());
        }
        fs::remove_file(path).unwrap();
    }
    let link = panel.join("dist/also.js");
    fs::hard_link(panel.join("dist/index.js"), &link).unwrap();
    assert!(pack_crate(&t.options).is_err());
    fs::remove_file(link).unwrap();
    for path in [panel.join("dist"), panel.clone(), pkg.join("panel-ui")] {
        let real = path.with_extension("real");
        fs::rename(&path, &real).unwrap();
        symlink(&real, &path).unwrap();
        if path.starts_with(&pkg) {
            assert!(validate_panel_assets(&pkg, ENTRY).is_err());
        } else {
            assert!(pack_crate(&t.options).is_err());
        }
        fs::remove_file(&path).unwrap();
        fs::rename(real, path).unwrap();
    }
}
