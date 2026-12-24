# StreamGG plugin for the Stream Deck app

Lets Stream Deck keys run StreamGG actions. The plugin only reports key presses and shows which keys are lit; what each key does is set in StreamGG › Settings › Control decks.

Protocol and security rules (ADR 0007): the plugin opens one WebSocket per Stream Deck device to `ws://127.0.0.1:47613` (no `Origin` header), waits for StreamGG's `challenge` and answers with `hello` (protocol version 2), keeps the pairing token StreamGG sends once in `paired` in its global settings and from then on proves it holds it with `proof`, HMAC-SHA256 of the challenge's nonce keyed with the token's SHA-256 hex, so the token is never sent again, and sends `key` messages with keys numbered row by row from the top left.

This package is separate from the app: it has its own `package.json` and is not part of the app bundle or its CI.

## Build and install

Requires Node.js 20 and the Stream Deck app 6.5 or later.

```sh
cd integrations/streamdeck
npm install
npm run build   # bundles src/plugin.js into com.streamgg.deck.sdPlugin/bin/plugin.js
npm run link    # installs the plugin folder into the Stream Deck app for development
npm run pack    # or: builds a .streamDeckPlugin file to share
```

Then, in the Stream Deck app, drag the "StreamGG key" action onto the keys you want to use, and in StreamGG open Settings › Control decks and press "Add this deck".

## Use

- Until the deck is paired in StreamGG, its keys do nothing.
- Removing the deck in StreamGG makes the plugin forget its token; the deck is offered for pairing again.
- If StreamGG is not running, the plugin retries with backoff (1 s up to 30 s).
- Key images are SVG placeholders in `com.streamgg.deck.sdPlugin/imgs/`; the plugin icon should be replaced with PNGs (`icon.png`, `icon@2x.png`) before publishing.
