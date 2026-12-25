//! Applications from Launch Services.

use std::ffi::{CStr, CString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSError, NSFileManager, NSString, NSURL};

use super::Application;

#[derive(Clone, Debug, Default)]
pub struct Env;

impl Env {
    pub fn current() -> Env {
        Env
    }
}

/// Path of the application bundle.
#[derive(Clone, Debug)]
pub struct Launcher(PathBuf);

fn url(path: &Path) -> Option<Retained<NSURL>> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: valid NUL-terminated path.
    Some(unsafe {
        NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
            NonNull::new(c.as_ptr().cast_mut())?,
            false,
            None,
        )
    })
}

fn path(url: &NSURL) -> PathBuf {
    // SAFETY: NUL-terminated, valid as long as `url`.
    let c = unsafe { CStr::from_ptr(url.fileSystemRepresentation().as_ptr()) };
    std::ffi::OsString::from_vec(c.to_bytes().to_vec()).into()
}

impl Launcher {
    pub fn starts(&self, files: &[PathBuf]) -> usize {
        files.len().min(1)
    }

    /// Also returns how many of the files were passed on.
    pub fn open(&self, files: &[PathBuf]) -> (usize, Result<(), String>) {
        let result = self.open_all(files);
        (if result.is_ok() { files.len() } else { 0 }, result)
    }

    fn open_all(&self, files: &[PathBuf]) -> Result<(), String> {
        let app = url(&self.0).ok_or("invalid path")?;
        let urls: Vec<_> = files.iter().filter_map(|p| url(p)).collect();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let done = block2::RcBlock::new(move |_: *mut NSRunningApplication, err: *mut NSError| {
            // SAFETY: null or a valid error during the call.
            let err = unsafe { err.as_ref() };
            let _ = tx.try_send(match err {
                Some(e) => Err(e.localizedDescription().to_string()),
                None => Ok(()),
            });
        });
        NSWorkspace::sharedWorkspace()
            .openURLs_withApplicationAtURL_configuration_completionHandler(
                &NSArray::from_retained_slice(&urls),
                &app,
                &NSWorkspaceOpenConfiguration::configuration(),
                Some(&done),
            );
        rx.recv_timeout(std::time::Duration::from_secs(60))
            .unwrap_or(Ok(()))
    }
}

pub fn applications(_env: &Env, samples: &[PathBuf]) -> Vec<Application> {
    let ws = NSWorkspace::sharedWorkspace();
    let mut found: Option<Vec<PathBuf>> = None;
    let mut default = None;
    for u in samples.iter().filter_map(|p| url(p)) {
        let apps: Vec<PathBuf> = ws
            .URLsForApplicationsToOpenURL(&u)
            .iter()
            .map(|u| path(&u))
            .collect();
        match &mut found {
            None => {
                default = ws.URLForApplicationToOpenURL(&u).map(|u| path(&u));
                found = Some(apps);
            }
            Some(f) => f.retain(|a| apps.contains(a)),
        }
    }
    let mut found = found.unwrap_or_default();
    found.sort_by_key(|a| Some(a) != default.as_ref());
    let files = NSFileManager::defaultManager();
    found
        .into_iter()
        .map(|p| {
            let name = files
                .displayNameAtPath(&NSString::from_str(&p.to_string_lossy()))
                .to_string();
            Application {
                name: name.strip_suffix(".app").unwrap_or(&name).to_string(),
                default: Some(&p) == default.as_ref(),
                launcher: Launcher(p),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_opens_images() {
        let dir = std::env::temp_dir().join(format!("pxlv-openwith-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = [dir.join("a.png"), dir.join("b.jpg")];
        for f in &files {
            image::RgbImage::new(4, 4).save(f).unwrap();
        }
        let apps = applications(&Env, &files);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(apps.iter().any(|a| a.name == "Preview"), "{apps:?}");
        assert!(apps.iter().filter(|a| a.default).count() <= 1);
    }
}
