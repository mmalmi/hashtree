# `@hashtree/nostr-pubsub`

Query public Nostr events across relays and the default Hashtree event archive.
The runtime discovers the archive from its signed announcements, follows root
updates, verifies events and merges duplicates by event ID. Root discovery
continues 300 ms after all relays but one have answered, for 5 s at most. Roots
that arrive later apply to the next read.

## Install

```bash
npm install @hashtree/nostr-pubsub nostr-tools
```

[Getting started](https://github.com/mmalmi/hashtree/blob/master/ts/GETTING_STARTED.md) · [API reference](https://github.com/mmalmi/hashtree/blob/master/ts/API.md)

## Public lookup

```typescript
import { createNostrRuntime } from '@hashtree/nostr-pubsub';

export async function listPackageHeads() {
  const nostr = createNostrRuntime();
  try {
    const { events } = await nostr.query([{ kinds: [32267], limit: 10 }]);
    return events;
  } finally {
    await nostr.close();
  }
}
```

Reuse the runtime across queries and subscriptions. Pass `relays` to the
constructor to choose the app's relays. Passing `relays` to an individual query
or subscription restricts its network reads to those relays. A cache-only read
also skips the archive. An unavailable archive reports incomplete history and
relay events can still arrive. Apps with their own public archive partitions
can add their publishers once using `additionalIndexAuthors`.

## Reading a specific snapshot

This local example builds an index, queries it through the adapter, and checks
whether all requested partitions were available. It generates a throwaway key;
apps should use their existing signer and persistent/remote block store.

```typescript
import { MemoryStore } from '@hashtree/core';
import { NostrEventStore } from '@hashtree/nostr';
import { HashtreeNostrEventReader } from '@hashtree/nostr-pubsub';
import { finalizeEvent, generateSecretKey } from 'nostr-tools';

const store = new MemoryStore();
const event = finalizeEvent({
  kind: 1, created_at: 1, tags: [], content: 'Indexed note',
}, generateSecretKey());
const root = await new NostrEventStore(store).add(null, event);
const reader = new HashtreeNostrEventReader({ store, roots: root });
const report = await reader.query([{ kinds: [1] }], {
  limit: 20, signal: AbortSignal.timeout(5_000),
});
if (!report.complete) throw new Error('Some partitions are unavailable');
console.log(report.events[0]?.event.content); // Indexed note
```

Create a reader with the new root when the publisher announces a new index, or
use the root provider described below. A fixed CID is a snapshot; the reader
does not discover mutable roots or relay events by itself.
`@hashtree/nostr` is used above to build sample data; it is not needed as a direct
app dependency when your app only reads existing roots.

## Router integration and replicas

The class structurally implements the `nostr-pubsub` 0.4 reader contract using
the same event and filter types. Both packages share `nostr-tools`
event/filter shapes, so the reader can be passed directly to the router while
keeping Hashtree out of the router core's dependency graph. `nostr-tools` is a
peer dependency so both packages use the same verified-event brand.

For multiple roots, supply the CIDs discovered by your app:

```ts
import { MemoryStore } from '@hashtree/core';
import { HashtreeNostrEventReader } from '@hashtree/nostr-pubsub';

const reader = new HashtreeNostrEventReader({
  store: new MemoryStore(),
  roots: [
    { partitionId: 'shared', replicaId: 'primary', root: sharedRoot },
    { partitionId: 'shared', replicaId: 'fallback', root: sharedReplicaRoot },
    { partitionId: 'personal', root: personalRoot },
  ],
});
```

Browser workers can inject one asynchronous signature-verification call per
replica query instead of running the default `nostr-tools` verifier once per
event:

```ts
const reader = new HashtreeNostrEventReader({
  store,
  roots,
  verifyEvents: async (events, { signal }) => {
    return await verifier.verifyEvents([...events], signal);
  },
});
```

The callback receives a frozen batch array containing defensive, throwaway
event copies. It must validate both the canonical event ID and Schnorr
signature, then return an actual array with exactly one boolean per event. A
malformed result or any `false` value marks that replica corrupt and continues
normal replica failover. Accepted events are separately copied, branded, and
deeply frozen, so verifier-side mutation cannot alter query results. Abort
signals and deadlines abort the query-scoped verifier signal while asynchronous
verification is in flight. Verifier implementations return `false` for invalid
events and reject only for operational failures; a rejection aborts the query
instead of mislabeling replica data as corrupt. Omitting `verifyEvents` retains
strict in-process Nostr ID and Schnorr signature verification.

Distinct `partitionId` values are additive and queried concurrently. Entries
with the same partition ID are replicas tried in order until one proves a
complete result, including a valid empty result. Results are signature-checked,
merged by event ID, deterministically ordered newest first, and globally
limited. Additive reads use at most eight concurrent partitions by default
(`maxConcurrentPartitions`, clamped to 1...64). When a global limit is present,
the reader incrementally retains only the merged top-k events instead of every
partition result.

A single `CID` or `null` is accepted as the `roots` value. For a very large or
catalog-backed index, implement `HashtreeNostrRootProvider`; its `snapshot`
method runs exactly once per query and receives the filters so it can select a
small relevant root set. This package intentionally does not define a catalog
schema.

NIP-50 `search` filters are rejected explicitly. Search should use a dedicated
Hashtree search index rather than pretending the event index implements NIP-50.
This reader also requires full lowercase 64-character values for `ids`,
`authors`, `#e`, and `#p`; NIP-01 hexadecimal prefix filters are rejected rather
than widened into an expensive full-index scan.
An incomplete partition is reported separately from a proven empty partition.
Abort signals and absolute deadlines bound root resolution and block reads.
