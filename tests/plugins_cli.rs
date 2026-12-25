use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "must-it-{}-{}-{}",
            label,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("failed to create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_executable(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("failed to create parent dir");
    }
    fs::write(path, content).expect("failed to write executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }
}

#[test]
fn cli_plugins_flag_lists_discovered_and_missing_plugins() {
    let tmp = TempDir::new("cliplugins");
    let cwd = tmp.path().join("repo");
    let cfg = tmp.path().join("cfg");
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&cfg).unwrap();
    fs::create_dir_all(&bin).unwrap();

    let local_docker = cwd.join(".must/plugins/must-docker");
    write_executable(&local_docker, "#!/bin/sh\n");
    let path_docker = bin.join("must-docker");
    write_executable(&path_docker, "#!/bin/sh\n");
    let path_s3 = bin.join("must-s3");
    write_executable(&path_s3, "#!/bin/sh\n");

    let must_bin = env!("CARGO_BIN_EXE_must");
    let cfg_plugins = cfg.join("must/plugins");

    // Works without a mustfile, listing empty search dirs and shadowed plugins
    let output = Command::new(must_bin)
        .arg("-p")
        .current_dir(&cwd)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("PATH", &bin)
        .output()
        .expect("failed to run must -p");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        format!(
            "docker: {}\nno plugins found {}\ndocker: {} (shadowed)\ns3: {}\n",
            local_docker.display(),
            cfg_plugins.display(),
            path_docker.display(),
            path_s3.display()
        )
    );

    // With a mustfile referencing a missing scheme (oci)
    fs::write(
        cwd.join("mustfile"),
        "oci://ghcr.io/nkijak/app:v1: docker://app:v1\n    echo push\n",
    )
    .unwrap();
    let output = Command::new(must_bin)
        .arg("--plugins")
        .current_dir(&cwd)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("PATH", &bin)
        .output()
        .expect("failed to run must --plugins");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        format!(
            "docker: {}\nno plugins found {}\ndocker: {} (shadowed)\ns3: {}\noci: not found\n",
            local_docker.display(),
            cfg_plugins.display(),
            path_docker.display(),
            path_s3.display()
        )
    );

    // Empty environment prints "no plugins found <path>" for dedicated dirs and once for PATH
    let empty_cwd = tmp.path().join("empty_repo");
    let empty_bin_1 = tmp.path().join("empty_bin_1");
    let empty_bin_2 = tmp.path().join("empty_bin_2");
    fs::create_dir_all(&empty_cwd).unwrap();
    fs::create_dir_all(&empty_bin_1).unwrap();
    fs::create_dir_all(&empty_bin_2).unwrap();
    let multi_path = std::env::join_paths([&empty_bin_1, &empty_bin_2]).unwrap();
    let output = Command::new(must_bin)
        .arg("-p")
        .current_dir(&empty_cwd)
        .env("XDG_CONFIG_HOME", &cfg)
        .env("PATH", multi_path)
        .output()
        .expect("failed to run must -p in empty env");
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        format!(
            "no plugins found {}\nno plugins found {}\nno plugins found on PATH\n",
            empty_cwd.join(".must/plugins").display(),
            cfg_plugins.display()
        )
    );
}
