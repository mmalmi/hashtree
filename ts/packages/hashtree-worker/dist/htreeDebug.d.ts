export interface HtreeDebugEntry {
    t: number;
    event: string;
    data?: Record<string, unknown>;
}
type DebugConsole = Pick<Console, 'log' | 'info' | 'warn' | 'error' | 'debug'>;
interface DebugCaptureState {
    installed: boolean;
    originalConsole: DebugConsole;
}
declare global {
    interface Window {
        __HTREE_DEBUG__?: boolean;
        __HTREE_DEBUG_LOG__?: HtreeDebugEntry[];
        __HTREE_DEBUG_CAPTURE__?: DebugCaptureState;
    }
}
export declare function isHtreeDebugEnabled(): boolean;
export declare function installHtreeDebugCapture(): void;
export declare function logHtreeDebug(event: string, data?: Record<string, unknown>): void;
export {};
//# sourceMappingURL=htreeDebug.d.ts.map