# @hashtree/fips-transport

Hashtree blob exchange over reliable TCP/FIPS streams.

[Getting started](https://github.com/mmalmi/hashtree/blob/master/ts/GETTING_STARTED.md) · [API reference](https://github.com/mmalmi/hashtree/blob/master/ts/API.md)

## Install

Install the FIPS peers from their immutable release archives alongside this
package. These two peers are not yet available in the npm registry:

```bash
npm install @hashtree/fips-transport@0.5.5 \
  https://github.com/mmalmi/fips-ts/releases/download/runtime-v0.0.67/fips-core-0.0.62.tgz \
  https://github.com/mmalmi/fips-ts/releases/download/runtime-v0.0.67/fips-transport-webrtc-0.0.66.tgz
```

With npm 12, add `--allow-remote=all` to this command and subsequent `npm install`
or `npm ci` commands, because the FIPS packages use release URL dependencies.

## Usage

This package keeps FIPS below Hashtree: FIPS discovers peers, signals transports,
and moves authenticated datagrams between node identities. TCP/FIPS owns
ordered byte delivery, flow control, and segment retransmission. Hashtree still
owns hash verification, peer choice, and cache writes. An interrupted direct
stream gets one retry; downstream aggregate failures are not retried across
hops. A peer that reports a miss or sends bytes with the wrong hash is skipped
for the rest of that lookup, and a directly observed corrupt peer is deferred
for 30 seconds whenever healthy alternatives exist (without faking absence on
misses). A hash mismatch leaves availability uncertain unless another peer
supplies valid bytes, and callers may pass an optional `AbortSignal` to cancel
pending lookups, including an outstanding connection or stream read. Other
callers remain independent. FIPS runtime 0.0.66 uses a 64-hop discovery budget
within the authenticated mesh.
The byte framing is documented in the
[networking protocol](https://github.com/mmalmi/hashtree/blob/master/docs/NETWORKING.md#blob-protocol-v1).

Browser providers join the shared FIPS discovery fabric by default:

```text
fips-overlay-v1
```

The adapter exposes one transport: `TcpBlobTransport`. It uses `@fips/tcp`
service 39018 and verifies each blob hash before returning or caching data:

The following integration snippet assumes `fipsNode` is an already-running
`FipsDatagramEndpoint` and `peerId` is the remote FIPS identity. For browser apps,
the managed provider below creates the node and discovery connection for you.

```ts
import { MemoryStore, sha256 } from '@hashtree/core';
import {
  TcpBlobTransport,
  DEFAULT_FIPS_DISCOVERY_APP,
} from '@hashtree/fips-transport';

const localStore = new MemoryStore();
const transport = new TcpBlobTransport({
  endpoint: fipsNode,
  localStore,
});

console.log(DEFAULT_FIPS_DISCOVERY_APP); // fips-overlay-v1
const hash = await sha256(new TextEncoder().encode('hello'));
const data = await transport.get(hash, [peerId]);
await transport.close();
```

`HashtreeWorkerClient` can use a managed browser FIPS node directly. FIPS owns
Nostr peer discovery and WebRTC signaling; this package only carries Hashtree
blob streams over authenticated FIPS service datagrams:

```ts
import { createBrowserHashtreeFipsProvider } from '@hashtree/fips-transport/browser';

const provider = await createBrowserHashtreeFipsProvider({
  deviceSecretKey,
  relays,
  localStore,
});

workerClient.setP2PProvider(provider);

// Shut down the provider before discarding the worker client.
await provider.stop();
```

Here `deviceSecretKey` is a persistent 32-byte device secret (bytes or hex),
`relays` is your relay URL list, `localStore` is the block cache, and `workerClient`
is an initialized [Hashtree worker client](https://github.com/mmalmi/hashtree/blob/master/ts/packages/hashtree-worker/README.md).
Keep the device secret private. Provider creation establishes discovery, not a
guarantee that a peer with a particular blob is online; handle misses, failures,
and reconnection in the app. Serving peers receive raw stored blobs; do not
serve decrypted files through the blob interface.

The discovery scope is configurable for isolated deployments, but applications
should normally stay on `fips-overlay-v1` so they share the generic FIPS transit
fabric rather than creating an application-specific discovery fabric.

Explicit worker `providerRoutes` retain their forwarding policy when the same
peer passes automatic service discovery. Discovered-only peers and explicitly
local-only routes stay local-only, as do requests with an explicit HTL of zero.

## Controlled inbound serving

`serveBlob(hash, peerId, signal, htl)` optionally supplies an incoming response
from an application-authorized source. It runs after peer admission, receives
the authenticated peer identity and the existing request's cancellation signal,
and must honor HTL 0 as local-only. Returned bytes are hash-verified. Return null
only for a confirmed miss or denied read; throw for incomplete or failed reads.
The hook does not replace the local store used by outgoing requests.

`getUploadLimitBytesPerSecond` optionally supplies a dynamic global response
limit. Null or zero means unlimited. Header and body writes share a one-second
bucket; partial writes refund unused capacity. Responses larger than the bucket
progress in smaller chunks within the original request deadline. Closing the
transport aborts pending serving callbacks and response writers.

## Durable browser discovery

`createBrowserHashtreeNostrProvider` keeps up to 256 current signed public peer
announcements in IndexedDB, scoped to the device identity and discovery app.
Restarted providers load them before network discovery, and ordinary peer REQ
queries can read the same local cache. Replacement, signature and expiration
checks still apply. Closing the provider drains storage work.

The application-facing Nostr source keeps one bounded latest feed of public posts,
profiles and public tree roots for the lifetime of the provider. Application
queries and subscriptions match this feed locally. A post, profile, search or
tree lookup cannot change another peer’s feed. Peers can receive events that an
application publishes and replay public discovery announcements. The browser’s
relay and browsing cache is private to the device.

Applications composing their own pubsub clients can use
`openBrowserAnnouncements` from the browser entry point and supply its discovery
provider, retained reader and lifecycle. Keep private discovery in a separate
owner-scoped store and apply the application's existing replay admission.

An empty relay list is supported by the persistent provider. A reachable FIPS
carrier is still needed for new WebRTC signaling; stored advertisements cannot
create connectivity when every first adjacency is unavailable.

### Sharing capacity

The browser provider shares a single FIPS budget between third-party transit
and inbound blob service. The default allows 8 KiB/s per new peer, 32 KiB/s
across new peers. Both limits refill continuously. Verified downloads earn one
byte of priority service per byte. Priority can use available capacity up to
the aggregate limit. A paying-peer check applies to the application's uploads
only. A local controller can use `provider.peerResourceBudget.sharing.setCredit`
to replace the remaining byte grant for an authenticated neighbor. Grants are
volatile. No payment is requested or sent by the allocator.

Set `peerResourcePolicy.sharing` to configure the aggregate byte and packet
limits, free allowances and pause callback. A larger free allowance lets peers
make one-way transfers without contributing. When no policy is supplied, the
browser provider pauses sharing if the browser reports cellular or data saver.
Private endpoint roles are unchanged.
