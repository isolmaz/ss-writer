//! The icons Explorer shows for file types.

use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;
use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
use windows::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHGetImageList,
    SHIL_EXTRALARGE, SHIL_LARGE,
};
use windows::core::{BOOL, HSTRING, Owned};

use crate::com::{OsResultExt, WinError};
use crate::fault::check;
use crate::wic::{DecodedImage, Wic};

/// The icon of the files with `extension` (with the dot; empty for files without one), at least
/// `side` pixels wide if Windows keeps one that large, else the largest it keeps for every type
/// (48 pixels at 100 % scaling of the main display, more at a higher one).
///
/// Only the type decides: no file is opened, so a program or a shortcut gets the icon of its
/// type and not the one it brings along. The first call for a type can take a while: call it on
/// a background thread, with COM initialized.
///
/// # Errors
/// Fails when the shell or WIC does.
pub fn type_icon(extension: &str, side: u32) -> Result<DecodedImage, WinError> {
    let name = HSTRING::from(format!("file{extension}"));
    let mut info = SHFILEINFOW::default();
    // SAFETY: `name` is NUL-terminated and outlives the call; `info` is a valid out-structure of
    // the size passed in.
    let found = unsafe {
        SHGetFileInfoW(
            &name,
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_USEFILEATTRIBUTES,
        )
    };
    check(BOOL::from(found != 0).ok()).ctx("icon of the file type")?;
    let mut icons = system_icons(SHIL_LARGE)?;
    if width_of(&icons)? < side {
        icons = system_icons(SHIL_EXTRALARGE)?;
    }
    // SAFETY: `icons` is a valid image list; the icon it makes belongs to the caller, and `Owned`
    // destroys it once.
    let icon = unsafe {
        Owned::new(check(icons.GetIcon(info.iIcon, ILD_TRANSPARENT.0)).ctx("image list icon")?)
    };
    // SAFETY: `icon` is valid until the end of the function.
    unsafe { Wic::new()?.icon_pixels(*icon) }
}

/// One of the lists in which the shell keeps the icons of all types.
fn system_icons(list: u32) -> Result<IImageList, WinError> {
    // SAFETY: plain call that returns a new reference or an error.
    check(unsafe { SHGetImageList(list as i32) }).ctx("system image list")
}

/// The width of the icons in `icons`, in pixels.
fn width_of(icons: &IImageList) -> Result<u32, WinError> {
    let (mut width, mut height) = (0, 0);
    // SAFETY: `icons` is valid and both out-parameters outlive the call.
    check(unsafe { icons.GetIconSize(&mut width, &mut height) }).ctx("image list icon size")?;
    Ok(width.unsigned_abs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::com::ComGuard;

    #[test]
    fn every_type_has_an_icon_and_a_larger_side_gets_a_larger_one() {
        let _com = ComGuard::apartment_threaded().unwrap();
        for extension in [".txt", ".exe", ".no-program-knows-this", ""] {
            let small = type_icon(extension, 1).unwrap();
            assert!(
                small
                    .bgra
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|pixel| pixel[3] != 0),
                "{extension:?} is not blank"
            );
            let large = type_icon(extension, u32::MAX).unwrap();
            assert!(large.width > small.width, "{extension:?}");
        }
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn every_failing_step_of_an_icon_is_reported_under_its_own_name() {
        use crate::fault::{all_failed, failed_step, sweep};

        let _com = ComGuard::apartment_threaded().unwrap();
        let steps = sweep(|| failed_step(type_icon(".txt", u32::MAX)));
        assert_eq!(
            steps,
            all_failed(&[
                "icon of the file type",
                "system image list",
                "image list icon size",
                "system image list",
                "image list icon",
                "create WIC factory",
                "WIC bitmap from icon",
                "WIC format converter",
                "WIC convert to PBGRA",
                "WIC GetSize",
                "WIC CopyPixels",
            ])
        );
    }
}
