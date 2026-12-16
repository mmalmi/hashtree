/**
 * @hashtree/nostr - Nostr integration for hashtree
 *
 * Provides Nostr ref resolving and event storage. Blob transport lives in
 * @hashtree/fips-transport; Nostr event distribution is independent of blob routing.
 */

// Fresh public root/event discovery defaults; saved relay choices remain authoritative.
export const DEFAULT_RELAYS: string[] = [
  'wss://relay.ditto.pub',
  'wss://relay.damus.io',
  'wss://relay.primal.net',
  'wss://relay.nostr.band',
  'wss://temp.iris.to',
  'wss://relay.snort.social',
];

// Ref resolvers
export {
  createNostrRefResolver,
  // Legacy alias
  createNostrRefResolver as createNostrRootResolver,
  type NostrRefResolverConfig,
  // Legacy alias
  type NostrRefResolverConfig as NostrRootResolverConfig,
  type NostrEvent,
  type NostrFilter,
  type Nip19Like,
  type VisibilityCallbacks,
  type ParsedTreeVisibility,
} from './resolver/index.js';

// Event storage and indexing
export {
  NOSTR_EVENT_ENVELOPE_VERSION,
  NostrEventStore,
  decodeStoredNostrEventMsgpack,
  encodeStoredNostrEventMsgpack,
  type NostrEventStoreOptions,
  type StoredNostrEvent,
  type NostrEventManifest,
  type ListEventsOptions,
  type NostrEventQuery,
  type NostrEventQueryValue,
} from './events.js';

export {
  COLLECTION_MANIFEST_METADATA_FILE,
  DEFAULT_NOSTR_EVENT_COLLECTION_SOURCE_ID,
  NOSTR_EVENT_ITEM_FORMAT,
  NOSTR_EVENT_PROJECTION_FORMAT,
  collectionManifestToNostrEventManifest,
  createNostrEventCollectionDefinition,
  createNostrEventCollectionSource,
  createNostrEventCollectionWriter,
  nostrEventCollectionManifestMetadata,
  nostrEventCollectionRootMetadata,
  nostrEventManifestToCollectionManifest,
} from './eventCollection.js';

export {
  MANIFEST_BY_AUTHOR_KIND_TIME,
  MANIFEST_BY_AUTHOR_TIME,
  MANIFEST_BY_ID,
  MANIFEST_BY_KIND_TIME,
  MANIFEST_BY_KIND_TIME_AUTHOR,
  MANIFEST_BY_TAG,
  MANIFEST_BY_TIME,
  MANIFEST_PARAMETERIZED_REPLACEABLE,
  MANIFEST_REPLACEABLE,
  parameterizedReplaceableKey,
  replaceableKey,
  kindTimeAuthorKey,
  tagPrefix,
} from './eventKeys.js';

export {
  encodeSignedNostrEventJson,
  decodeSignedNostrEventJson,
  storeSignedNostrEventSnapshot,
  readSignedNostrEventSnapshot,
  parseHashtreeRootEvent,
  isHashtreeRootKind,
  HASHTREE_LABEL,
  HASHTREE_ROOT_KIND,
  HASHTREE_LEGACY_ROOT_KIND,
  HASHTREE_ROOT_KINDS,
  type ParsedHashtreeRootEvent,
  type SnapshotTreeLike,
  type SnapshotTarget,
} from './snapshot.js';

export {
  storeTreeEventSnapshot,
  readTreeEventSnapshot,
  fetchLatestTreeEventSnapshot,
  watchLatestTreeEventSnapshot,
  compareTreeEventSnapshots,
  isNewerTreeEventSnapshot,
  snapshotMatchesRootCid,
  resolveSnapshotRootCid,
  type TreeEventSnapshotInfo,
  type TreeEventSnapshotQuery,
  type FetchLatestTreeEventSnapshotConfig,
  type WatchTreeEventSnapshotsConfig,
} from './treeEventSnapshots.js';

export {
  buildTreeEventSnapshotPermalink,
  parseTreeEventSnapshotPermalink,
  normalizeTreeEventSnapshotLinkKey,
  type TreeEventSnapshotPermalink,
  type BuildTreeEventSnapshotPermalinkOptions,
} from './treeEventSnapshotPermalinks.js';

export {
  createReplaceablePublishQueue,
  replaceableEventCoordinateFromTemplate,
  replaceableEventCoordinateKey,
  type ReplaceableEventCoordinate,
  type ReplaceableEventTemplateLike,
  type ReplaceablePublishQueueConfig,
  type ReplaceablePublishRequest,
  type ReplaceablePublishOutcome,
} from './replaceablePublish.js';

export {
  resolvePublishLabels,
  type ResolvePublishLabelsOptions,
} from './publishLabels.js';

export {
  BLOSSOM_SERVER_LIST_KIND,
  MAX_AUTHOR_BLOSSOM_SERVERS,
  sanitizeAuthorBlossomServerUrl,
  isNewerReplaceableEvent,
  parseAuthorBlossomServerListEvent,
  selectLatestBlossomServers,
  mergeBlossomServersWithAuthorReadServers,
  mergeBlossomServersWithOwnServers,
  mergeBlossomServersForPublish,
  buildBlossomServerListEventTemplate,
  type BlossomServerConfigLike,
  type BlossomServerListEventLike,
  type SanitizeAuthorBlossomUrlOptions,
  type ParseAuthorBlossomEventOptions,
  type MergeOwnBlossomServersOptions,
  type MergeBlossomServersForPublishOptions,
  type BuildBlossomServerListEventOptions,
  type BlossomServerListEventTemplate,
} from './blossomServers.js';

// Routed full-text Nostr event search catalog, projection, overlay, and query engine
export * from './search/index.js';
