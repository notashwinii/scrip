# Security

Scrip is early beta software. Its design and code have **not** been independently audited yet.
Please don't rely on it for secrets you could not afford to lose until that changes.

## Reporting a problem

Please report security problems privately through GitHub: open the repository's **Security**
tab and choose **Report a vulnerability**. Don't open a public issue for them.

Include what you found, how to reproduce it, and what an attacker gains. You'll get a reply
within a few days. Fixes are released as soon as they are ready, and reporters are credited
unless they ask not to be.

## What Scrip protects, and what it doesn't

The README's [How it works](README.md#how-it-works) section is the reference. In short:

- Clip content travels only between your paired devices, over encrypted connections. Public
  relays forward encrypted bytes they cannot read.
- A spool stores drops sealed with a key derived from your mesh secret. It cannot read them,
  but it does see your mesh's mailbox id, drop sizes, times and IP addresses
  ([details](README.md#deliver-to-devices-that-are-offline-spool)).
- A guest room link *is* its key: anyone holding the link can read and change the room
  ([trust model](README.md#what-the-link-allows-trust-model)).
- Anyone who holds a device of your mesh, or its mesh secret, can read your clips. Key rotation
  is not implemented yet.

In scope: the protocol, the apps, `scripd`, the spool server and the guest page. Out of scope:
denial of service against a spool you don't operate, and attacks that need full control of an
already paired device.
