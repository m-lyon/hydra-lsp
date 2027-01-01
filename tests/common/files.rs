//! The files of a test workspace.

use std::fs;
use std::path::Path;
use std::time::Duration;

/// Code that launches a config. hydrust does not read its `version_base`.
pub const LAUNCHER: &str =
    "import hydra\n\n@hydra.main(version_base=VERSION, config_path=None)\ndef main(cfg): ...\n";

/// [`LAUNCHER`] as Python can run it.
pub const NONE_LAUNCHER: &str =
    "import hydra\n\n@hydra.main(version_base=None, config_path=None)\ndef main(cfg): ...\n";

/// A project file with one context, a launch of `conf/config.yaml` by [`LAUNCHER`].
pub const PROJECT: &str =
    "[[context]]\nmain = \"launch:main\"\nconfig-path = \"conf\"\nconfig-name = \"config\"\n";

pub fn write(root: &Path, path: &str, contents: impl AsRef<[u8]>) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let previous = fs::metadata(&path).and_then(|data| data.modified()).ok();
    fs::write(&path, contents).unwrap();
    // The server sees a change through the modification time, and a rewrite inside one
    // tick of the file system clock keeps the time.
    if let Some(previous) = previous {
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(previous + Duration::from_secs(1)))
            .unwrap();
    }
}

/// Write the virtual environment `venv` under `root`, with the installed files `packages`.
pub fn write_venv(root: &Path, venv: &str, packages: &[(&str, &str)]) {
    let home = root.join("base/bin");
    fs::create_dir_all(&home).unwrap();
    let settings = format!("home = {}\nversion = 3.12.0\n", home.display());
    write(root, &format!("{venv}/pyvenv.cfg"), &settings);
    for (path, contents) in packages {
        write(root, &installed(venv, path), contents);
    }
}

/// The path of the installed file `path` of the virtual environment `venv`.
pub fn installed(venv: &str, path: &str) -> String {
    let site_packages = match cfg!(windows) {
        true => "Lib/site-packages",
        false => "lib/python3.12/site-packages",
    };
    format!("{venv}/{site_packages}/{path}")
}
