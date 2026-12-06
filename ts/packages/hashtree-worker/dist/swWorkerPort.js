export function lookupWorkerPort(registry, clientId, clientKey) {
    if (clientKey && registry.byClientKey.has(clientKey)) {
        return registry.byClientKey.get(clientKey) ?? null;
    }
    if (clientId && registry.byClientId.has(clientId)) {
        return registry.byClientId.get(clientId) ?? null;
    }
    return registry.defaultPort;
}
export async function waitForWorkerPort(lookup, options) {
    const timeoutMs = options?.timeoutMs ?? 5000;
    const intervalMs = options?.intervalMs ?? 50;
    let port = lookup();
    if (port)
        return port;
    if (options?.subscribe) {
        return await new Promise((resolve) => {
            let settled = false;
            let timer = null;
            let unsubscribe = null;
            const finish = (value) => {
                if (settled)
                    return;
                settled = true;
                if (timer)
                    clearTimeout(timer);
                unsubscribe?.();
                resolve(value);
            };
            const check = () => {
                const next = lookup();
                if (next)
                    finish(next);
            };
            unsubscribe = options.subscribe(check);
            // Re-check after subscribing in case registration occurred synchronously.
            check();
            if (!settled) {
                timer = setTimeout(() => finish(lookup()), timeoutMs);
            }
        });
    }
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, intervalMs));
        port = lookup();
        if (port)
            return port;
    }
    return null;
}
//# sourceMappingURL=swWorkerPort.js.map