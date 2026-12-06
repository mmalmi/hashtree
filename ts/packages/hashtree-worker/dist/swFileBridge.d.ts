import type { FileRequest } from './swFileRequest.js';
export interface SwClientLike {
    readonly id?: string;
    readonly url?: string;
    postMessage(message: unknown, transfer?: Transferable[]): void;
}
export interface SwClientsLike {
    get(id: string): Promise<SwClientLike | undefined>;
    matchAll(options?: {
        type?: string;
        includeUncontrolled?: boolean;
    }): Promise<readonly SwClientLike[]>;
}
export interface SwMessageEventLike {
    readonly data: Record<string, unknown> | null | undefined;
    readonly ports?: readonly MessagePort[];
    readonly source?: unknown;
}
export interface SwGlobalScopeLike {
    readonly clients: SwClientsLike;
    addEventListener(type: 'message', listener: (event: SwMessageEventLike) => void): void;
}
export interface SwFileBridgeOptions {
    selfScope: SwGlobalScopeLike;
    portTimeoutMs: number;
    streamInactivityTimeoutMs: number;
    portRegistrationWaitMs: number;
    portRegistrationRetryWaitMs: number;
    portRegistrationIntervalMs: number;
    applyResponseHeaders?: (headers: Headers) => void;
}
export interface SwFileBridge {
    registerMessageHandler(): void;
    serveFile(request: FileRequest, clientId?: string | null, clientKey?: string | null, referrer?: string | null): Promise<Response>;
}
export declare function createSwFileBridge(options: SwFileBridgeOptions): SwFileBridge;
//# sourceMappingURL=swFileBridge.d.ts.map