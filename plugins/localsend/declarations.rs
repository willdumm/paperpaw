//! What LocalSend declares: its screen, the action that opens it with its
//! place in the tools, and the events it hears (its server, the requests to
//! it, its announcements).
use paperpaw_sdk::native::declare::{
    ActionDecl, Declarations, DeclareError, EventKind, Instances, MenuEntryDecl, ScreenDecl,
};

/// Callback tokens: stable within this plugin.
pub const OPEN_TOKEN: u32 = 1;
pub const SCREEN: u32 = 10;
/// The server started, failed or stopped; a request to it; an announcement.
pub const SERVER_EVENT: u32 = 2;
pub const SERVED_REQUEST: u32 = 3;
pub const BROADCAST: u32 = 4;

/// The receiving screen, one at a time.
pub fn screens<F: FnMut(&[u8]) -> Result<(), i32>>(
    d: &mut Declarations<F>,
) -> Result<(), DeclareError> {
    d.screen(ScreenDecl::new("screen", "localsend.title", SCREEN).instances(Instances::Single))?;
    d.submit()?;
    Ok(())
}

/// The action, its place in the tools beside the transfer, and its icon.
pub fn navigation<F: FnMut(&[u8]) -> Result<(), i32>>(
    d: &mut Declarations<F>,
) -> Result<(), DeclareError> {
    d.action(ActionDecl::new("open", "localsend.title", OPEN_TOKEN))?;
    let mut entry = MenuEntryDecl::new("core.tools", "localsend.open");
    entry.order = 47;
    d.menu_entry(entry)?;
    d.icon("localsend.open", "transfer")?;
    d.submit()?;
    Ok(())
}

/// The server's events, its requests and the announcements' ends.
pub fn events<F: FnMut(&[u8]) -> Result<(), i32>>(
    d: &mut Declarations<F>,
) -> Result<(), DeclareError> {
    d.subscribe_event(EventKind::Server, SERVER_EVENT)?;
    d.subscribe_event(EventKind::ServedRequest, SERVED_REQUEST)?;
    d.subscribe_event(EventKind::Broadcast, BROADCAST)?;
    d.submit()?;
    Ok(())
}
