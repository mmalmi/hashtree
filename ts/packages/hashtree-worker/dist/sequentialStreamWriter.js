export function createSequentialStreamWriter(options) {
    const { writer, inactivityTimeoutMs = 0, timeoutMessage = 'Timed out waiting for stream data', onTimeout, onError, onClosed, setTimeoutFn = setTimeout, clearTimeoutFn = clearTimeout, } = options;
    let writeChain = Promise.resolve();
    let timeoutId = null;
    let accepting = true;
    let closed = false;
    const clearInactivityTimer = () => {
        if (timeoutId !== null) {
            clearTimeoutFn(timeoutId);
            timeoutId = null;
        }
    };
    const settleClosed = () => {
        if (closed)
            return;
        closed = true;
        clearInactivityTimer();
        onClosed?.();
    };
    const abortWith = (reason) => {
        if (closed)
            return;
        accepting = false;
        clearInactivityTimer();
        void writer.abort(reason).catch(() => { }).finally(settleClosed);
    };
    const fail = (error) => {
        if (closed)
            return;
        onError?.(error);
        abortWith(error);
    };
    const armInactivityTimer = () => {
        if (inactivityTimeoutMs <= 0 || closed || !accepting)
            return;
        clearInactivityTimer();
        timeoutId = setTimeoutFn(() => {
            const error = new Error(timeoutMessage);
            onTimeout?.(error);
            abortWith(error);
        }, inactivityTimeoutMs);
    };
    // Propagate downstream reader cancellation (e.g. browser seeking or aborting
    // a range request) immediately instead of waiting for the next chunk write.
    void writer.closed?.then(undefined, (error) => {
        if (!closed && accepting) {
            fail(error);
        }
    });
    return {
        enqueue(chunk) {
            if (closed || !accepting)
                return;
            armInactivityTimer();
            writeChain = writeChain
                .then(() => {
                if (closed)
                    return undefined;
                return writer.write(chunk);
            })
                .catch(fail);
        },
        close() {
            if (closed || !accepting)
                return;
            accepting = false;
            clearInactivityTimer();
            writeChain
                .then(() => {
                if (closed)
                    return undefined;
                return writer.close();
            })
                .then(settleClosed)
                .catch(fail);
        },
        abort(reason) {
            abortWith(reason);
        },
        dispose() {
            clearInactivityTimer();
        },
    };
}
//# sourceMappingURL=sequentialStreamWriter.js.map