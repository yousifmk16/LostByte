//! The qpdf sidecar (Apache-2.0, shipped as a separate exe): locating it and running the
//! lossless repack and `--check`. Spawned without a console window on Windows.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A located qpdf executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qpdf {
    pub exe: PathBuf,
}

fn exe_name() -> String {
    format!("qpdf{}", std::env::consts::EXE_SUFFIX)
}

/// Output of one qpdf run.
#[derive(Debug, Clone)]
pub struct QpdfRun {
    /// Process exit code (qpdf: 0 ok, 2 errors, 3 warnings).
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Qpdf {
    /// qpdf in `dir`, also in its `bin` subfolder (the layout of the official Windows zip).
    pub fn in_dir(dir: &Path) -> Option<Self> {
        [dir.join(exe_name()), dir.join("bin").join(exe_name())]
            .into_iter()
            .find(|p| p.is_file())
            .map(|exe| Qpdf { exe })
    }

    /// Looks next to the running exe (also in a `qpdf` subfolder), then in `configured`
    /// (a folder, or qpdf's own path), then on PATH, then in the installer's Program Files folder.
    pub fn locate(configured: Option<&Path>) -> Option<Self> {
        if let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            && let Some(q) = Self::in_dir(&dir).or_else(|| Self::in_dir(&dir.join("qpdf")))
        {
            return Some(q);
        }
        if let Some(c) = configured {
            if c.is_file() {
                return Some(Qpdf {
                    exe: c.to_path_buf(),
                });
            }
            if let Some(q) = Self::in_dir(c) {
                return Some(q);
            }
        }
        crate::absolute_search_dirs(std::env::var_os("PATH"))
            .iter()
            .find_map(|d| Self::in_dir(d))
            .or_else(|| {
                let pf = PathBuf::from(std::env::var_os("ProgramFiles")?);
                pf.is_absolute().then(|| Self::in_dir(&pf.join("qpdf"))).flatten()
            })
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.stdin(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
            cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        }
        cmd
    }

    /// Runs qpdf with `args` to completion.
    pub fn run(&self, args: &[OsString]) -> Result<QpdfRun, String> {
        let out = crate::cpu::output(self.command().args(args))
            .map_err(|e| format!("cannot run {}: {e}", self.exe.display()))?;
        Ok(QpdfRun {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// The lossless repack command line.
    pub fn optimize_args(input: &Path, output: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "--object-streams=generate",
            "--compress-streams=y",
            "--recompress-flate",
            "--compression-level=9",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        args.push(crate::path_arg(input));
        args.push(crate::path_arg(output));
        args
    }

    /// Repacks `input` into `output`. Warnings (exit code 3) count as failure: qpdf only warns
    /// when it had to work around damage, and a damaged file is not rewritten.
    pub fn optimize(&self, input: &Path, output: &Path) -> Result<(), String> {
        let r = self.run(&Self::optimize_args(input, output))?;
        match r.code {
            Some(0) => Ok(()),
            Some(3) => Err(format!(
                "qpdf warned about the file: {}",
                first_lines(&r.stderr, 3)
            )),
            c => Err(format!(
                "qpdf failed ({c:?}): {}",
                first_lines(&r.stderr, 3)
            )),
        }
    }

    /// `qpdf --check file`: structure and every stream decode. Any warning fails.
    pub fn check(&self, file: &Path) -> Result<(), String> {
        let r = self.run(&["--check".into(), crate::path_arg(file)])?;
        match r.code {
            Some(0) => Ok(()),
            c => Err(format!(
                "qpdf --check failed ({c:?}): {}",
                first_lines(&format!("{}{}", r.stderr, r.stdout), 3)
            )),
        }
    }
}

fn first_lines(s: &str, n: usize) -> String {
    s.lines()
        .filter(|l| !l.trim().is_empty())
        .take(n)
        .collect::<Vec<_>>()
        .join(" | ")
}
