//! Atur Cloud from the desktop: signing in through the browser, keeping the
//! session, and the automations API. Nothing here draws; the Automations
//! window (`views::automations`) uses it.

pub(crate) mod account;
pub(crate) mod api;
pub(crate) mod automation;
pub(crate) mod save;
pub(crate) mod signin;
pub(crate) mod t3_import;
