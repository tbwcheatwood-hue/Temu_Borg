# Console conversations

The console keeps chats in the browser. Nothing is sent to a server to store them.

`localStorage` key: `lm-swarm.conversations`

```json
{
  "version": 1,
  "activeId": "<uuid>",
  "conversations": [
    {
      "id": "<uuid>",
      "title": "first 40 characters of the first user message",
      "titleEdited": false,
      "pinned": false,
      "createdAt": 0,
      "updatedAt": 0,
      "messages": [{ "role": "user", "content": "..." }],
      "meta": {
        "model": "(auto: first loaded)",
        "backend": "swarm",
        "protocol": "auto",
        "runMode": "automatic",
        "tools": true
      }
    }
  ]
}
```

A chat is written after the user message is sent and again when the assistant turn finishes. Preview images are kept only when they are small `data:` URLs. A QR named in the reply still loads from `GET /v1/workspace/qr-<hex>.png` after a reload. Changing the model, protocol, backend, tools switch, or run mode does not wipe the open chat.

To drop every saved chat, use **clear all chats** at the bottom of the chats pane, or remove the `lm-swarm.conversations` key in the browser's local storage. The gateway key and admin key use different keys and stay put.
