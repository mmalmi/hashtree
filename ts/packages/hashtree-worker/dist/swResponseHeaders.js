export function addCrossOriginHeaders(response) {
    if (response.type === 'opaque' || response.type === 'opaqueredirect') {
        return response;
    }
    const headers = new Headers(response.headers);
    headers.set('Cross-Origin-Embedder-Policy', 'credentialless');
    headers.set('Cross-Origin-Opener-Policy', 'same-origin');
    return new Response(response.body, {
        status: response.status,
        statusText: response.statusText,
        headers,
    });
}
export function addCORPHeader(response) {
    if (response.type === 'opaque' || response.type === 'opaqueredirect') {
        return response;
    }
    const headers = new Headers(response.headers);
    headers.set('Cross-Origin-Resource-Policy', 'same-origin');
    headers.set('Cross-Origin-Embedder-Policy', 'credentialless');
    return new Response(response.body, {
        status: response.status,
        statusText: response.statusText,
        headers,
    });
}
export function applyCrossOriginSwHeaders(headers) {
    headers.set('Cross-Origin-Resource-Policy', 'cross-origin');
    headers.set('Cross-Origin-Embedder-Policy', 'credentialless');
    headers.set('Access-Control-Allow-Origin', '*');
}
const ACTIVE_DOCUMENT_MIME_TYPES = new Set([
    'text/html',
    'application/xhtml+xml',
    'image/svg+xml',
    'application/xml',
    'text/xml',
    'application/javascript',
    'text/javascript',
    'application/x-javascript',
    'text/ecmascript',
    'application/ecmascript',
]);
const ACTIVE_DOWNLOAD_MIME_TYPES = new Set([
    'text/html',
    'application/xhtml+xml',
    'application/xml',
    'text/xml',
    'application/javascript',
    'text/javascript',
    'application/x-javascript',
    'text/ecmascript',
    'application/ecmascript',
]);
function normalizedMimeType(contentType) {
    return (contentType ?? '').split(';')[0]?.trim().toLowerCase() ?? '';
}
function isActiveDocumentMime(mime) {
    return ACTIVE_DOCUMENT_MIME_TYPES.has(mime) || mime.endsWith('+xml') || mime.endsWith('+html');
}
function sanitizeContentDisposition(value) {
    const match = /^attachment;\s*filename="([\s\S]*)"$/i.exec(value.trim());
    if (!match)
        return value;
    const safeName = match[1]
        .replace(/[\r\n\0"\\/]/g, '_')
        .replace(/^\.+$/, 'file')
        || 'file';
    return `attachment; filename="${safeName}"`;
}
export function hardenHtreeResponseHeaders(headers) {
    headers.delete('Access-Control-Allow-Origin');
    headers.set('Cross-Origin-Resource-Policy', 'same-origin');
    headers.set('Cross-Origin-Embedder-Policy', 'credentialless');
    headers.set('X-Content-Type-Options', 'nosniff');
    const disposition = headers.get('Content-Disposition');
    if (disposition) {
        headers.set('Content-Disposition', sanitizeContentDisposition(disposition));
    }
    const mime = normalizedMimeType(headers.get('Content-Type'));
    if (isActiveDocumentMime(mime)) {
        // Isolate any directly navigated or framed HTML/SVG/XML into a unique opaque
        // sandbox origin with scripts disabled while still allowing <img> SVG rendering.
        headers.set('Content-Security-Policy', "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:");
        if (!disposition && (ACTIVE_DOWNLOAD_MIME_TYPES.has(mime) || (mime.endsWith('+xml') && mime !== 'image/svg+xml') || mime.endsWith('+html'))) {
            headers.set('Content-Disposition', 'attachment');
        }
    }
    else {
        headers.set('Content-Security-Policy', "script-src 'none'; frame-ancestors 'self'");
    }
}
export function addHtreeSecurityHeaders(response) {
    if (response.type === 'opaque' || response.type === 'opaqueredirect') {
        return response;
    }
    const headers = new Headers(response.headers);
    hardenHtreeResponseHeaders(headers);
    return new Response(response.body, {
        status: response.status,
        statusText: response.statusText,
        headers,
    });
}
//# sourceMappingURL=swResponseHeaders.js.map