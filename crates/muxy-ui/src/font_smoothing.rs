//! Text weight as GPUI 0.2 drew it.

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSUserDefaults, ns_string};

/// GPUI 0.3 thickens light glyphs unless `AppleFontSmoothing` is 0, which
/// macOS leaves unset by default. Registers 0 as this app's fallback, so text
/// keeps its earlier weight while a value the user sets still wins.
pub fn keep_glyph_weight() {
    let zero: Retained<AnyObject> = Retained::into_super(Retained::into_super(
        Retained::into_super(NSNumber::new_i32(0)),
    ));
    let key: &NSString = ns_string!("AppleFontSmoothing");
    let fallback = NSDictionary::from_retained_objects(&[key], &[zero]);
    // SAFETY: the dictionary maps a string key to an NSNumber, as defaults expect.
    unsafe { NSUserDefaults::standardUserDefaults().registerDefaults(&fallback) };
}
