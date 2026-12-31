//! Federated Kitty graphics placement hiding and ticketed replay tests,
//! driven in-process through `FederatedShell` and `HostDisplay` with no real sockets.

use std::io::{self, Write};
use std::time::Duration;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;

use crate::ipc::protocol::{self, ClientMessage, FrameDiff, ServerMessage};

use super::dock::MachinePopup;
use super::graphics::HostPlacements;
use super::shell::{Endpoint, SurfaceCandidate, SURFACE_PREPARE_TIMEOUT};
use super::test_support::ShellFixture;

#[test]
fn host_placement_inventory_deletes_only_displayed_ids_and_retries_io_failure() {
    let mut inventory = HostPlacements::default();
    inventory.observe(
        b"\x1b_Ga=t,i=10001;AAAA\x1b\\\x1b_Ga=p,i=10000,p=1;\x1b\\\x1b_Ga=p,i=1,p=1;\x1b\\",
    );
    inventory.observe(b"\x1b_Ga=d,d=i,i=10000,p=1;\x1b\\");
    struct Fail;
    impl Write for Fail {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    assert!(inventory.hide(&mut Fail).is_err());
    let mut bytes = Vec::new();
    inventory.hide(&mut bytes).unwrap();
    assert_eq!(bytes, b"\x1b_Ga=d,d=i,i=10000,q=2;\x1b\\");
    bytes.clear();
    inventory.hide(&mut bytes).unwrap();
    assert!(bytes.is_empty());
    inventory.observe(b"\x1b_Ga=p,i=10002,p=1;\x1b\\\x1b_Ga=d,d=I,i=10002;\x1b\\");
    inventory.hide(&mut bytes).unwrap();
    assert!(bytes.is_empty());
}

#[test]
fn machine_selector_does_not_consume_host_graphics() {
    let mut f = ShellFixture::new();
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    assert!(f.shell.dock.selector_open);
    f.input(ClientMessage::HostGraphics { supported: true })
        .unwrap();
    assert!(matches!(
        f.take_local(),
        Some(ClientMessage::HostGraphics { supported: true })
    ));
}

#[test]
fn federated_selector_and_delete_hide_owned_placements_then_ticketed_replay() {
    let mut f = ShellFixture::new();
    f.add_online_machine("inactive", None, None);
    let mut frame = protocol::frame_from_buffer(
        &ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24)),
        Some((3, 4)),
        true,
        protocol::HostCursorStyle::default(),
    );
    frame.graphics =
        b"\x1b_Ga=t,i=10000;AAAA\x1b\\\x1b_Ga=p,i=10000,p=1,c=10,r=10,z=1;\x1b\\".to_vec();

    for popup in 0..3 {
        f.local(ServerMessage::Frame(frame.clone())).unwrap();
        f.clear_output();
        match popup {
            0 => f.local(ServerMessage::OpenMachineSelector).unwrap(),
            1 => {
                f.shell.dock.machine_popup = Some(MachinePopup::Menu {
                    machine_id: "other".into(),
                    label: "other".into(),
                    anchor: (20, 10),
                    rect: None,
                    remove_rect: None,
                    selected: 0,
                });
                f.shell.dock.dirty = true;
            }
            _ => {
                f.shell.dock.machine_popup = Some(MachinePopup::Confirm {
                    machine_id: "other".into(),
                    label: "other".into(),
                    rect: None,
                    confirm_rect: None,
                    cancel_rect: None,
                    removing: false,
                    error: None,
                });
                f.shell.dock.dirty = true;
            }
        }
        // Entry points use the real shell renderer via tick/PaintDock.
        f.tick().unwrap();
        let bytes = String::from_utf8_lossy(f.output_bytes()).into_owned();
        let deleted = bytes.find("a=d,d=i,i=10000,q=2").unwrap();
        assert!(
            deleted < bytes.find("<hide>").unwrap(),
            "delete before painting popup"
        );
        assert!(!bytes.contains("d=A"));
        assert!(!bytes.contains("d=I"));

        let before = f.output_bytes().to_vec();
        f.remote("inactive", "default", ServerMessage::Frame(frame.clone()))
            .unwrap();
        assert_eq!(f.output_bytes(), before, "inactive endpoint never paints");

        // Close overlay with Esc (goes through FederatedShell -> FederatedDock).
        f.input(ClientMessage::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )))
        .unwrap();
        let ticket = f.shell.candidate.as_ref().unwrap().ticket;
        let before = f.output_bytes().to_vec();
        let mut wrong_size = frame.clone();
        wrong_size.width = 79;
        for message in [
            ServerMessage::Frame(frame.clone()),
            ServerMessage::PreparedFrame {
                ticket: ticket.wrapping_sub(1),
                frame: frame.clone(),
            },
            ServerMessage::PreparedFrame {
                ticket,
                frame: wrong_size,
            },
            ServerMessage::FrameDiff(FrameDiff {
                width: 80,
                height: 24,
                runs: Vec::new(),
                cursor: Some((1, 1)),
                cursor_visible: true,
                cursor_style: protocol::HostCursorStyle::default(),
                graphics: frame.graphics.clone(),
            }),
        ] {
            f.local(message).unwrap();
        }
        assert_eq!(f.output_bytes(), before);

        if popup == 0 {
            // Reopening while a replay is in flight cannot let its old ticket
            // paint through the modal or leave the next close permanently stuck.
            f.local(ServerMessage::OpenMachineSelector).unwrap();
            f.local(ServerMessage::PreparedFrame {
                ticket,
                frame: frame.clone(),
            })
            .unwrap();
            assert_eq!(f.output_bytes(), before);
            f.input(ClientMessage::Key(KeyEvent::new(
                KeyCode::Esc,
                KeyModifiers::NONE,
            )))
            .unwrap();
            assert_ne!(f.shell.candidate.as_ref().unwrap().ticket, ticket);
        }

        let ticket = f.shell.candidate.as_ref().unwrap().ticket;
        f.local(ServerMessage::PreparedFrame {
            ticket,
            frame: frame.clone(),
        })
        .unwrap();
        assert_eq!(*f.endpoint(), Endpoint::Local);
        assert!(f.shell.candidate.is_none());
        assert_eq!(f.display.last_cursor(), Some((3, 4)));
        assert!(f.display.cursor_visible());
        let bytes = String::from_utf8_lossy(f.output_bytes());
        let clear = bytes.rfind("<clear>").unwrap();
        let upload = bytes.rfind("a=t,i=10000").unwrap();
        let place = bytes.rfind("a=p,i=10000").unwrap();
        assert!(clear < upload && upload < place);
    }

    // Cancelling a popup during a user-requested switch preserves that exact
    // remote candidate instead of queueing a restore of Local.
    f.shell.candidate = Some(SurfaceCandidate {
        ticket: 123,
        endpoint: Endpoint::Remote {
            machine_id: "chosen".into(),
            session: "review".into(),
        },
        welcomed: true,
        ready: true,
        shell_dock: None,
        boot_id: Some(7),
        deadline: f.now + SURFACE_PREPARE_TIMEOUT + Duration::from_secs(1),
    });
    f.local(ServerMessage::OpenMachineSelector).unwrap();
    f.input(ClientMessage::Key(KeyEvent::new(
        KeyCode::Esc,
        KeyModifiers::NONE,
    )))
    .unwrap();
    assert_eq!(f.shell.candidate.as_ref().unwrap().ticket, 123);
    assert_eq!(*f.endpoint(), Endpoint::Local);
}
