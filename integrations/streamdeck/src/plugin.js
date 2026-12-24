// StreamGG plugin for the Stream Deck app. One WebSocket to StreamGG per Stream Deck device;
// protocol and security rules: ../README.md.
import { createHash, createHmac } from "node:crypto";
import streamDeck, { DeviceType, SingletonAction } from "@elgato/streamdeck";
import WebSocket from "ws";

const URL = "ws://127.0.0.1:47613";
// Version 2: the plugin proves it holds its token instead of sending it.
const VERSION = 2;
const MAX_BACKOFF = 30_000;
// After `rejected` StreamGG will refuse this device until the user removes it there: try rarely.
const REJECTED_BACKOFF = 60_000;

/** Pairing tokens by device id, kept in the plugin's global settings. */
let tokens = {};

async function saveToken(device, token) {
  tokens = { ...tokens };
  if (token) tokens[device] = token;
  else delete tokens[device];
  await streamDeck.settings.setGlobalSettings({ tokens });
}

class StreamGGKey extends SingletonAction {
  manifestId = "com.streamgg.deck.key";

  onKeyDown(ev) {
    send(ev.action, true);
  }

  onKeyUp(ev) {
    send(ev.action, false);
  }

  onWillAppear(ev) {
    paint(ev.action.device.id);
  }

  /** Visible keys of this action on one device. */
  keysOn(device) {
    return [...this.actions].filter((a) => a.device.id === device && a.isKey() && a.coordinates);
  }
}

const key = new StreamGGKey();

/** Open sessions by device id. */
const sessions = new Map();

/**
 * HMAC-SHA256 of StreamGG's nonce keyed with the token's SHA-256 hex (what StreamGG keeps), so
 * whatever listens on the port never learns the token itself.
 */
function proof(token, nonce) {
  const key = createHash("sha256").update(token).digest("hex");
  return createHmac("sha256", key).update(nonce).digest("hex");
}

/** Keys are numbered row by row from the top left. */
function index(device, coordinates) {
  return coordinates.row * device.size.columns + coordinates.column;
}

function send(action, pressed) {
  const session = sessions.get(action.device.id);
  if (!session?.socket || session.socket.readyState !== WebSocket.OPEN || !action.coordinates) return;
  const message = { type: "key", key: index(action.device, action.coordinates), pressed };
  session.socket.send(JSON.stringify(message));
}

function paint(deviceId) {
  const session = sessions.get(deviceId);
  if (!session) return;
  for (const action of key.keysOn(deviceId)) {
    action.setState(session.lit.has(index(action.device, action.coordinates)) ? 1 : 0);
  }
}

function connect(device, retry = false) {
  if (sessions.has(device.id) && !retry) return;
  const session = sessions.get(device.id) ?? { attempt: 0, lit: new Set(), timer: undefined, socket: undefined };
  sessions.set(device.id, session);
  // `ws` sends no Origin header unless asked to; StreamGG refuses handshakes that carry one.
  const socket = new WebSocket(URL, { maxPayload: 4096 });
  session.socket = socket;
  let delay;

  socket.on("open", () => {
    session.attempt = 0;
  });

  socket.on("message", async (data, binary) => {
    if (binary) return;
    let message;
    try {
      message = JSON.parse(data.toString());
    } catch {
      return;
    }
    switch (message?.type) {
      // StreamGG speaks first; the hello answers its nonce.
      case "challenge": {
        if (message.version !== VERSION || typeof message.nonce !== "string") {
          socket.close();
          break;
        }
        const token = tokens[device.id];
        socket.send(
          JSON.stringify({
            type: "hello",
            version: VERSION,
            device: device.id,
            name: device.name,
            model: DeviceType[device.type] ?? "Stream Deck",
            columns: device.size.columns,
            rows: device.size.rows,
            proof: token ? proof(token, message.nonce) : null,
          }),
        );
        break;
      }
      case "paired":
        if (typeof message.token === "string") await saveToken(device.id, message.token);
        break;
      case "forget":
        await saveToken(device.id, undefined);
        session.lit.clear();
        paint(device.id);
        break;
      case "rejected":
        await saveToken(device.id, undefined);
        delay = REJECTED_BACKOFF;
        break;
      case "lit":
        if (Array.isArray(message.keys)) {
          session.lit = new Set(message.keys.filter(Number.isInteger));
          paint(device.id);
        }
        break;
    }
  });

  socket.on("error", () => {}); // "close" follows and reconnects
  socket.on("close", () => {
    if (sessions.get(device.id) !== session || session.socket !== socket) return;
    session.socket = undefined;
    session.lit.clear();
    paint(device.id);
    // StreamGG not running: 1 s, 2 s, 4 s … up to 30 s.
    delay ??= Math.min(MAX_BACKOFF, 1000 * 2 ** Math.min(session.attempt++, 5));
    session.timer = setTimeout(() => connect(device, true), delay);
  });
}

function disconnect(deviceId) {
  const session = sessions.get(deviceId);
  if (!session) return;
  sessions.delete(deviceId);
  clearTimeout(session.timer);
  session.socket?.close();
}

streamDeck.actions.registerAction(key);
await streamDeck.connect();
// Tokens first, so the first hello of a paired device carries its proof.
tokens = (await streamDeck.settings.getGlobalSettings()).tokens ?? {};
streamDeck.devices.onDeviceDidConnect((ev) => connect(ev.device));
streamDeck.devices.onDeviceDidDisconnect((ev) => disconnect(ev.device.id));
for (const device of streamDeck.devices) {
  if (device.isConnected) connect(device);
}
