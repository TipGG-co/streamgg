//! MIDI transport: pads of MIDI controllers are deck keys (ADR 0007).

use std::collections::{BTreeSet, HashMap};
use std::thread;
use std::time::Duration;

use crate::services::AppHandle;
use midir::{MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};
use tokio::sync::broadcast::error::TryRecvError;

use super::{
    DeckKind, DeckNotice, FoundDeck, LitMap, TransportState, found, lost, press, set_transport,
    subscribe_lit, subscribe_notices,
};
use crate::services::db::Store;

const FIRST_NOTE: u8 = 36;
const PADS: u8 = 16;
const TICK: Duration = Duration::from_millis(100);
const TICKS_PER_SCAN: u32 = 20;
const NOTE_ON_CH1: u8 = 0x90;

struct Port {
    _input: MidiInputConnection<()>,
    output: Option<MidiOutputConnection>,
    /// Pads we last sent as lit.
    lit: BTreeSet<u16>,
}

/// Starts the transport on its own thread.
pub fn start(app: &AppHandle) {
    let app = app.clone();
    let spawned = thread::Builder::new().name("deck-midi".into()).spawn({
        let app = app.clone();
        move || run(&app)
    });
    if spawned.is_err() {
        set_transport(&app, DeckKind::Midi, TransportState::Unavailable);
    }
}

fn run(app: &AppHandle) {
    let Ok(lister) = MidiInput::new("StreamGG decks") else {
        set_transport(app, DeckKind::Midi, TransportState::Unavailable);
        return;
    };
    set_transport(app, DeckKind::Midi, TransportState::Ready);

    let mut lit_rx = subscribe_lit(app);
    let mut notices = subscribe_notices(app);
    let mut ports: HashMap<String, Port> = HashMap::new();
    let mut tick = 0u32;
    let mut resync = true;

    loop {
        if tick.is_multiple_of(TICKS_PER_SCAN) {
            scan(app, &lister, &mut ports);
            resync = true;
        }
        tick = tick.wrapping_add(1);

        if lit_rx.has_changed().unwrap_or(false) {
            lit_rx.borrow_and_update();
            resync = true;
        }
        loop {
            match notices.try_recv() {
                Ok(DeckNotice::Removed {
                    kind: DeckKind::Midi,
                    ..
                }) => resync = true,
                Ok(_) | Err(TryRecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
        if resync {
            resync = false;
            let lit = lit_rx.borrow().clone();
            sync_lights(app, &lit, &mut ports);
        }
        thread::sleep(TICK);
    }
}

/// Opens new input ports, drops vanished ones and reports both to the core.
fn scan(app: &AppHandle, lister: &MidiInput, ports: &mut HashMap<String, Port>) {
    let present: Vec<(String, midir::MidiInputPort)> = lister
        .ports()
        .into_iter()
        .filter_map(|p| lister.port_name(&p).ok().map(|n| (n, p)))
        .collect();

    let gone: Vec<String> = ports
        .keys()
        .filter(|n| !present.iter().any(|(p, _)| p == *n))
        .cloned()
        .collect();
    for name in gone {
        ports.remove(&name);
        lost(app, DeckKind::Midi, &name);
    }

    for (name, port) in present {
        if ports.contains_key(&name) {
            continue;
        }
        // The callback must not hold a lock of ours: `press` may block on the engine.
        let handle = app.clone();
        let device = name.clone();
        let Ok(input) = MidiInput::new("StreamGG decks") else {
            continue;
        };
        let Ok(conn) = input.connect(
            &port,
            "streamgg-in",
            move |_, bytes, _| {
                if let Some((pad, pressed)) = parse(bytes) {
                    press(&handle, DeckKind::Midi, &device, pad, pressed);
                }
            },
            (),
        ) else {
            continue;
        };
        ports.insert(
            name.clone(),
            Port {
                _input: conn,
                output: open_output(&name),
                lit: BTreeSet::new(),
            },
        );
        found(
            app,
            FoundDeck {
                kind: DeckKind::Midi,
                device: name.clone(),
                name,
                model: String::new(),
                columns: 4,
                rows: 4,
                session: 0,
            },
        );
    }
}

/// The output port with the same name, if the device has one.
fn open_output(name: &str) -> Option<MidiOutputConnection> {
    let out = MidiOutput::new("StreamGG decks").ok()?;
    let port = out
        .ports()
        .into_iter()
        .find(|p| out.port_name(p).is_ok_and(|n| n == name))?;
    out.connect(&port, "streamgg-out").ok()
}

fn sync_lights(app: &AppHandle, lit: &LitMap, ports: &mut HashMap<String, Port>) {
    let store = app.state::<Store>();
    for (name, port) in ports.iter_mut() {
        let wanted: BTreeSet<u16> = match store.deck_for(DeckKind::Midi, name) {
            Ok(Some(id)) => lit
                .get(&id)
                .map(|k| k.iter().copied().collect())
                .unwrap_or_default(),
            _ => BTreeSet::new(),
        };
        let messages = light_messages(&port.lit, &wanted);
        if messages.is_empty() {
            continue;
        }
        match port.output.as_mut() {
            Some(out) => {
                // A failed send keeps `lit` unchanged so the next sync retries.
                if messages.iter().all(|m| out.send(m).is_ok()) {
                    port.lit = wanted;
                }
            }
            None => port.lit = wanted,
        }
    }
}

/// MIDI bytes to turn pad lights from `current` into `wanted`: only the pads that change.
fn light_messages(current: &BTreeSet<u16>, wanted: &BTreeSet<u16>) -> Vec<[u8; 3]> {
    let pad = |p: &u16| u8::try_from(*p).ok().filter(|p| *p < PADS);
    current
        .symmetric_difference(wanted)
        .filter_map(|p| {
            let on = wanted.contains(p);
            pad(p).map(|i| [NOTE_ON_CH1, FIRST_NOTE + i, if on { 127 } else { 0 }])
        })
        .collect()
}

/// A MIDI message as (pad, pressed). Only notes 36..=51 on any channel count.
fn parse(bytes: &[u8]) -> Option<(u16, bool)> {
    let [status, note, velocity, ..] = *bytes else {
        return None;
    };
    let pressed = match status & 0xF0 {
        0x90 => velocity > 0,
        0x80 => false,
        _ => return None,
    };
    let pad = note.checked_sub(FIRST_NOTE).filter(|p| *p < PADS)?;
    Some((u16::from(pad), pressed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_press_and_release_pads() {
        assert_eq!(parse(&[0x90, 36, 100]), Some((0, true)));
        assert_eq!(parse(&[0x99, 51, 1]), Some((15, true)));
        assert_eq!(parse(&[0x90, 40, 0]), Some((4, false)));
        assert_eq!(parse(&[0x80, 40, 64]), Some((4, false)));
        assert_eq!(parse(&[0x8F, 36, 0]), Some((0, false)));
    }

    #[test]
    fn everything_else_is_ignored() {
        assert_eq!(parse(&[0x90, 35, 100]), None);
        assert_eq!(parse(&[0x90, 52, 100]), None);
        assert_eq!(parse(&[0xB0, 36, 100]), None);
        assert_eq!(parse(&[0xF8]), None);
        assert_eq!(parse(&[0x90, 36]), None);
        assert_eq!(parse(&[0x90]), None);
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[0xF0, 36, 100, 0xF7]), None);
    }

    #[test]
    fn lights_send_only_changes() {
        let set = |k: &[u16]| k.iter().copied().collect::<BTreeSet<u16>>();
        assert!(light_messages(&set(&[1]), &set(&[1])).is_empty());
        assert_eq!(
            light_messages(&set(&[1, 2]), &set(&[2, 3])),
            vec![[0x90, 37, 0], [0x90, 39, 127]]
        );
        assert_eq!(
            light_messages(&set(&[]), &set(&[16, 300])),
            Vec::<[u8; 3]>::new()
        );
    }
}
