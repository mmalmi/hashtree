export { HashtreeNostrEventReader } from './reader.js';
export {
  parseNip50SearchQuery,
  queryRoutedSearchCatalog,
  type ParsedNip50Search,
  type RoutedSearchFilterResult,
} from './searchQuery.js';

export type {
  NostrEventReaderContract,
  NostrEvent,
  NostrEventSource,
  NostrEventSourceKind,
  NostrFilter,
  NostrReaderQueryEvent,
  NostrReaderQueryOptions,
  NostrReaderQueryReport,
  NostrVerifiedEvent,
} from './nostrTypes.js';

export type {
  HashtreeNostrEventBatchVerifier,
  HashtreeNostrEventReaderOptions,
  HashtreeNostrEventVerificationContext,
  HashtreeNostrPartitionReport,
  HashtreeNostrQueryOptions,
  HashtreeNostrQueryReport,
  HashtreeNostrReplicaAttempt,
  HashtreeNostrReplicaStatus,
  HashtreeNostrRootEntry,
  HashtreeNostrRootProvider,
  HashtreeNostrRootSnapshotContext,
  HashtreeNostrRoots,
} from './types.js';

export {
  HashtreeNostrFilterError,
  HashtreeNostrReplicaCorruptError,
  HashtreeNostrReplicaUnavailableError,
  HashtreeNostrUnsupportedSearchError,
} from './types.js';

export { HashtreeRuntimeEventStore } from './runtimeStore.js';
export type { HashtreeRuntimeState, HashtreeRuntimeStateStorage } from './runtimeStore.js';

export { createNostrRuntime, type PublicNostrRuntimeOptions } from './publicRuntime.js';
export {
  createHashtreeEventIndexSource,
  DEFAULT_EVENT_INDEX_NAME,
  DEFAULT_EVENT_INDEX_SOURCE_ID,
  DEFAULT_PUBLIC_EVENT_INDEX_AUTHOR,
  type HashtreeEventIndexSource,
  type HashtreeEventIndexSourceOptions,
} from './eventIndexSource.js';
export type { NostrRuntime } from 'nostr-pubsub';
