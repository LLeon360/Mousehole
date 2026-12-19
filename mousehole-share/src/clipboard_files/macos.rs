//! File lists on the macOS clipboard, as file URLs on the general pasteboard.

use std::path::PathBuf;

use objc2::ClassType;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, ProtocolObject};
use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSString, NSURL};

use super::FileClipboardError;

pub fn set_files(paths: &[PathBuf]) -> Result<(), FileClipboardError> {
    let mut urls: Vec<Retained<NSURL>> = Vec::with_capacity(paths.len());
    for p in paths {
        match p.to_str() {
            Some(s) => urls.push(NSURL::fileURLWithPath(&NSString::from_str(s))),
            None => log::warn!(
                "clipboard: skipping file with non-UTF-8 path: {}",
                p.display()
            ),
        }
    }
    if urls.is_empty() {
        return Err(FileClipboardError::Empty);
    }
    let placed = urls.len();

    let writers: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = urls
        .into_iter()
        .map(ProtocolObject::from_retained)
        .collect();
    let write_objects = NSArray::from_retained_slice(&writers);

    // Do not add the older `NSFilenamesPboardType` as well. Apple warns against using both
    // pasteboard APIs for the same change.
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    if !pasteboard.writeObjects(&write_objects) {
        return Err(FileClipboardError::Backend(
            "NSPasteboard writeObjects returned false".into(),
        ));
    }
    log::debug!("placed {placed} file(s) on clipboard via NSPasteboard");
    Ok(())
}

pub fn get_files() -> Result<Vec<PathBuf>, FileClipboardError> {
    let classes: Retained<NSArray<AnyClass>> = NSArray::from_slice(&[NSURL::class()]);
    let pasteboard = NSPasteboard::generalPasteboard();
    // SAFETY: `classes` is a valid `NSArray` of `Class` objects and we pass no
    // options dictionary, matching the documented `readObjectsForClasses:` use.
    let objects = match unsafe { pasteboard.readObjectsForClasses_options(&classes, None) } {
        Some(objs) => objs,
        None => return Ok(Vec::new()),
    };

    // iterating would need the `NSEnumerator` feature of objc2-foundation
    let mut paths = Vec::new();
    for i in 0..objects.count() {
        if let Ok(url) = objects.objectAtIndex(i).downcast::<NSURL>() {
            if !url.isFileURL() {
                continue;
            }
            if let Some(path) = url.path() {
                paths.push(PathBuf::from(path.to_string()));
            }
        }
    }
    Ok(paths)
}
