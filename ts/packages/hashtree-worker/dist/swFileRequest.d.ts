export interface FileRequest {
    type: 'hashtree-file';
    requestId: string;
    npub?: string;
    nhash?: string;
    treeName?: string;
    path: string;
    start: number;
    end?: number;
    rangeHeader?: string | null;
    mimeType: string;
    download?: boolean;
}
export interface MutableFileRequestInput {
    requestId: string;
    npub: string;
    treeName: string;
    filePath: string;
    rangeHeader: string | null;
    mimeType: string;
    forceDownload: boolean;
}
export declare function buildMutableFileRequest(input: MutableFileRequestInput): FileRequest;
export interface ImmutableFileRequestInput {
    requestId: string;
    nhash: string;
    filePath: string;
    rangeHeader: string | null;
    mimeType: string;
    forceDownload: boolean;
}
export declare function buildImmutableFileRequest(input: ImmutableFileRequestInput): FileRequest;
//# sourceMappingURL=swFileRequest.d.ts.map