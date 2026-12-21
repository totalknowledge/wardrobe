# Wardrobe Server

Wardrobe Server (`wardrobe-server`) is the standalone Wardrobe daemon. It hosts the Wardrobe BSON document database so multiple clients can connect over TCP with mutual TLS, or over a Unix socket. Documents keep their relationships: nested values stay embedded, related records live in drawers, and reads hydrate pointers back into documents.

Current release: **0.26.1221**

## Pull

```bash
docker pull totalknowledge/wardrobe-server:0.26.1221
docker pull totalknowledge/wardrobe-server:latest
```

## Ports and storage

| Setting | Value |
| --- | --- |
| TCP port | `24842` |
| Data volume | `/var/lib/wardrobe` |
| Process user | `wardrobe` |
| Stop signal | `SIGTERM` |

The image command binds TCP on `0.0.0.0:24842` with data under `/var/lib/wardrobe`. Publish the port and mount a persistent data volume:

```bash
docker run -d --name wardrobe \
  -p 24842:24842 \
  -v wardrobe-data:/var/lib/wardrobe \
  totalknowledge/wardrobe-server:0.26.1221
```

That default start uses disabled authentication. Wardrobe refuses a non-localhost bind in that mode, so a usable container needs managed or external mutual TLS, or an explicit local-only bind. The [deployment guide](https://totalknowledge.github.io/wardrobe/deployment.html#docker-bootstrap) covers Docker volumes, certificate bootstrap, and `wardrobe.toml`.

## Links

- Source: [https://github.com/totalknowledge/wardrobe](https://github.com/totalknowledge/wardrobe)
- Documentation: [https://totalknowledge.github.io/wardrobe/](https://totalknowledge.github.io/wardrobe/)
- Downloads: [https://totalknowledge.github.io/wardrobe/downloads.html](https://totalknowledge.github.io/wardrobe/downloads.html)
- Deployment: [https://totalknowledge.github.io/wardrobe/deployment.html](https://totalknowledge.github.io/wardrobe/deployment.html)

Wardrobe Server is licensed under the Business Source License 1.1.
