function parseRangeHeader(rangeHeader) {
    if (!rangeHeader) {
        return { start: 0 };
    }
    const match = rangeHeader.match(/bytes=(\d*)-(\d*)/);
    if (!match) {
        return { start: 0 };
    }
    return {
        start: match[1] ? parseInt(match[1], 10) : 0,
        end: match[2] ? parseInt(match[2], 10) : undefined,
    };
}
export function buildMutableFileRequest(input) {
    const { start, end } = parseRangeHeader(input.rangeHeader);
    return {
        type: 'hashtree-file',
        requestId: input.requestId,
        npub: input.npub,
        treeName: input.treeName,
        path: input.filePath,
        start,
        end,
        rangeHeader: input.rangeHeader,
        mimeType: input.mimeType,
        download: input.forceDownload,
    };
}
export function buildImmutableFileRequest(input) {
    const { start, end } = parseRangeHeader(input.rangeHeader);
    return {
        type: 'hashtree-file',
        requestId: input.requestId,
        nhash: input.nhash,
        path: input.filePath,
        start,
        end,
        rangeHeader: input.rangeHeader,
        mimeType: input.mimeType,
        download: input.forceDownload,
    };
}
//# sourceMappingURL=swFileRequest.js.map