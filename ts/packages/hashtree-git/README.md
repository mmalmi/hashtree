# @hashtree/git

Pure-TypeScript helpers for reading Git repositories stored in Hashtree and
interoperating with `htree://` repository URLs and Nostr root events.

Works in browsers and Node.js with zero `wasm-git` requirement — suitable for
`iris-git`, `gittr`, `gitworkshop.dev`, and other decentralized Git frontends.
To clone/push via standard `git`, install the
[Rust Git remote helper](https://github.com/mmalmi/hashtree/blob/master/rust/README.md#build-from-source).

## Features

- **`htree://` URL & visibility helpers:** Parse/build mutable `htree://<npub>/<repo>[#fragment]`
  and immutable read-only `htree://nhash1...[/<name>]` snapshot URLs, and resolve Nostr root CIDs.
- **Native Git-on-Hashtree reader (SHA-1 & SHA-256):** Read `.git` refs, `HEAD`, loose objects,
  v2 packfiles/indexes (including `OFS_DELTA` and `REF_DELTA`), split commit-graphs with
  changed-path Bloom filters, commit logs, trees, file contents, and tree diffs directly from
  any `@hashtree/core` `HashTree` reader.

## Usage

```typescript
import { buildHtreeUrl, parseHtreeUrl } from '@hashtree/git';

const url = buildHtreeUrl('self', 'myrepo', { visibility: 'private' });
const parsed = parseHtreeUrl(url);
console.log(url);               // htree://self/myrepo#private
console.log(parsed.repo);       // myrepo
console.log(parsed.visibility); // private
```

Read a SHA-1 or SHA-256 Git repository directly from any `@hashtree/core` `HashTree`
and build immutable `htree://nhash1...` snapshot URLs:

```typescript
import { HashTree, MemoryStore } from '@hashtree/core';
import {
  buildHtreeNhashUrl,
  getCommitDiffEntries,
  getFileAtCommit,
  getGitLog,
  parseHtreeUrl,
  readGitRefs,
} from '@hashtree/git';

const tree = new HashTree({ store: new MemoryStore() });
const { cid: rootCid } = await tree.putDirectory([]);
const pinned = buildHtreeNhashUrl(rootCid, 'myrepo');
const parsedPin = parseHtreeUrl(pinned);

const refs = await readGitRefs(tree, rootCid);
const commits = await getGitLog(tree, rootCid, { depth: 20 });
const diff = await getCommitDiffEntries(tree, rootCid, 'HEAD');
const readme = await getFileAtCommit(tree, rootCid, 'HEAD', 'README.md');
console.log(parsedPin.repo, refs.branches.length, commits.length, diff.length, readme);
```

Optional fast synchronous zlib inflation (e.g. `fflate`'s `unzlibSync`) can be
plugged in once via `configureGitInflate(unzlibSync)`; otherwise standard
`DecompressionStream('deflate')` is used automatically.

`self` is a local CLI identity alias; share an owner's `npub` URL or an
immutable `nhash` snapshot URL with others. Keep URLs containing `#k=...`
private to the intended readers.

`parseHtreeVisibility(tags)` reads key-disclosure metadata and
`resolveHtreeRootCid({ tags, content, linkKey, requirePrivate, decryptSelfKey })`
extracts a usable CID; private roots need a decrypt callback. Verify the signed
Nostr event, expected author, kind, and tree name before trusting it. See
[Nostr root discovery](https://github.com/mmalmi/hashtree/blob/master/ts/packages/hashtree-nostr/README.md).
