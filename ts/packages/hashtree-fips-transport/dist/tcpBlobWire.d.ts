import { type Hash } from '@hashtree/core';
export declare const TCP_BLOB_SERVICE_PORT = 39018;
export declare const TCP_BLOB_MAGIC = 72;
export declare const TCP_BLOB_VERSION = 1;
export declare const TCP_BLOB_DEFAULT_HTL = 10;
export declare const TCP_BLOB_MAX_HTL = 10;
export declare const TCP_BLOB_MAX_BYTES: number;
export declare const HEADER_BYTES = 7;
export declare const REQUEST_BYTES = 36;
export interface TcpBlobResponseHeader {
    found: boolean;
    size: number;
}
export declare function encodeTcpBlobRequest(hash: Uint8Array, htl?: number): Uint8Array;
export declare function decodeTcpBlobRequest(request: Uint8Array): {
    hash: Hash;
    htl: number;
};
export declare function encodeTcpBlobResponseHeader(found: boolean, size: number): Uint8Array;
export declare function decodeTcpBlobResponseHeader(header: Uint8Array): TcpBlobResponseHeader;
export declare function bytesEqual(left: Uint8Array, right: Uint8Array): boolean;
export declare function checkHtl(htl: number): void;
export declare function sleep(ms: number, signal: AbortSignal, secondary?: AbortSignal): Promise<void>;
export declare function withAbort<T>(pending: Promise<T>, signal: AbortSignal, secondary?: AbortSignal): Promise<T>;
export declare function normalizePeerKey(peer: string): string;
export declare function randomIsnSeed(): bigint;
export declare function combineSignals(primary: AbortSignal, secondary: AbortSignal): AbortSignal;
//# sourceMappingURL=tcpBlobWire.d.ts.map