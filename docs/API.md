# API reference

Base: `http://<swarm-ip>:8080/v1`

## GET /v1/models
List models known to the swarm (from local registry + peer reports).
Response: OpenAI-compatible `{ object: "list", data: [ { id, object, owned_by, loaded, node } ] }`.

## POST /v1/chat/completions
Create a chat completion, routed to the best node.
Body: `{ model, messages[], stream?, temperature?, top_p?, top_k?, max_tokens?, seed? }`.
Response (non-stream): OpenAI `chat.completion`.
Response (stream): `text/event-stream` SSE chunks, `data: ...` then `data: [DONE]`.

## GET /health
Gateway health: `{ status, service, endpoint }`.

## WebSocket /telemetry
Real-time hardware + inference samples pushed every 1000ms:
`{ node_id, timestamp, hardware, link?, inference? }`.

## Integration examples

Python OpenAI SDK:
```python
from openai import OpenAI
client = OpenAI(base_url="http://<swarm-ip>:8080/v1", api_key="optional-key")
r = client.chat.completions.create(model="swarm/coder", messages=[{"role":"user","content":"hi"}])
```

curl:
```bash
curl -N http://<swarm-ip>:8080/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"swarm/architect","messages":[{"role":"user","content":"hello"}],"stream":true}'
```

Continue / Cline / Open WebUI: set the model provider base URL to `http://<swarm-ip>:8080/v1` and use role aliases (`swarm/coder`, `swarm/architect`) as model names.
