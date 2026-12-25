# Compressed game payload (wire bytes, format version 1)

Owner: `regia_net::payload_compress` (ADR-16964). Not a file: one game message a server compressed for one client. The
layout is fingerprinted from `regia_net::COMPRESSED_PAYLOAD_LAYOUT` (format `compressed-payload` in
`docs/formats/format-hashes.ron`). A layout change is a new version, and the version is negotiated before the first
frame, so the frame itself carries none.

## Negotiation

| Step | Bytes | When |
|---|---|---|
| offer | behind the tick sync: the timeline byte (`u8`, 0 before the server's first tick skip), then the version (`u8`, 1) | every tick sync of a server with `ServerConfig::payload_compression.enabled` |
| accept | lane 7 (`u8`), then the version (`u8`, 1), reliable | once per connection, by a client that decodes the version |

A client from before this format ignores bytes behind the tick sync, so it never accepts and is never sent a compressed
frame. A server that made no offer treats lane 7 as an unknown lane. An accept with another version or another length is
a malformed message.

## Frame

| Field | Encoding | Meaning |
|---|---|---|
| lane | `u8` | 6 |
| raw length | unsigned LEB128, 1 to 5 bytes | bytes of the message once decoded |
| stream | raw DEFLATE (RFC 1951), no zlib header or checksum | the message as lane 0 would carry it, without the lane byte |

Only a server sends it, only on a reliable stream. Lane 6 from a client, or on the unreliable channel, is an unknown
lane.

## Reader rules

- A raw length over the link's `max_reliable_message_bytes` is refused before anything is allocated.
- The output stops at the raw length. A stream that decodes to more or fewer bytes, or is not DEFLATE, is refused.
- A client decodes at most 64 MiB in one receive.
- A refused frame ends the connection with a protocol error: only a broken or hostile server sends one.

## Sender rules (the sender's choice only)

- Each message is compressed on its own, with nothing kept from the one before.
- A message under `PayloadCompression::min_bytes` (512), or one that would not shrink, goes out on lane 0.
- A message holding bytes a client chose is never compressed. See ADR-16964 for the threat argument.
