import { DEFAULT_IGNORE_PATTERNS, filterByGitignore, parseGitignore, } from './gitignore.js';
const MAX_GITIGNORE_BYTES = 256 * 1024;
const MAX_DIRECTORY_DEPTH = 64;
function sanitizeRelativePath(rawPath) {
    if (!rawPath || rawPath.includes('\0'))
        return null;
    const normalized = rawPath.replace(/\\/g, '/').replace(/^\/+/, '');
    if (!normalized)
        return null;
    const segments = normalized.split('/');
    const clean = [];
    for (const segment of segments) {
        if (!segment || segment === '.')
            continue;
        if (segment === '..')
            return null;
        clean.push(segment);
    }
    return clean.length > 0 ? clean.join('/') : null;
}
export function readFilesFromWebkitDirectory(files) {
    const result = [];
    let gitignoreFile = null;
    let rootDirName = null;
    for (let i = 0; i < files.length; i++) {
        const file = files[i];
        if (!file)
            continue;
        const rawPath = file.webkitRelativePath || file.name;
        const relativePath = sanitizeRelativePath(rawPath);
        if (!relativePath)
            continue;
        const slashIdx = relativePath.indexOf('/');
        if (!rootDirName && slashIdx > 0) {
            rootDirName = relativePath.slice(0, slashIdx);
        }
        if (slashIdx > 0 && relativePath.indexOf('/', slashIdx + 1) === -1 && relativePath.slice(slashIdx + 1) === '.gitignore') {
            gitignoreFile = file;
        }
        result.push({ file, relativePath });
    }
    return {
        files: result,
        hasGitignore: gitignoreFile !== null,
        gitignorePatterns: null,
        rootDirName,
    };
}
export async function parseGitignoreFromFile(file) {
    const slice = file.size > MAX_GITIGNORE_BYTES ? file.slice(0, MAX_GITIGNORE_BYTES) : file;
    const content = await slice.text();
    return parseGitignore(content);
}
export function findGitignoreFile(files, rootDirName) {
    return files.find((file) => {
        const parts = file.relativePath.split('/');
        if (rootDirName) {
            return parts.length === 2 && parts[0] === rootDirName && parts[1] === '.gitignore';
        }
        return parts.length === 2 && parts[1] === '.gitignore';
    }) || null;
}
export function applyGitignoreFilter(files, patterns, includeDefaults = true) {
    const allPatterns = includeDefaults ? [...DEFAULT_IGNORE_PATTERNS, ...patterns] : patterns;
    return filterByGitignore(files, allPatterns);
}
export function applyDefaultIgnoreFilter(files) {
    return filterByGitignore(files, DEFAULT_IGNORE_PATTERNS);
}
export function hasDirectoryItems(dataTransfer) {
    if (!dataTransfer.items)
        return false;
    for (let i = 0; i < dataTransfer.items.length; i++) {
        const item = dataTransfer.items[i];
        if (item?.kind === 'file') {
            const entry = item.webkitGetAsEntry?.();
            if (entry?.isDirectory)
                return true;
        }
    }
    return false;
}
async function readEntry(entry, basePath, results, depth = 0) {
    if (depth > MAX_DIRECTORY_DEPTH)
        return;
    if (entry.isFile) {
        const safePath = sanitizeRelativePath(basePath);
        if (!safePath)
            return;
        const fileEntry = entry;
        const file = await new Promise((resolve, reject) => {
            fileEntry.file(resolve, reject);
        });
        results.push({ file, relativePath: safePath });
        return;
    }
    if (entry.isDirectory) {
        const dirEntry = entry;
        const reader = dirEntry.createReader();
        let entries = [];
        do {
            const batch = await new Promise((resolve, reject) => {
                reader.readEntries(resolve, reject);
            });
            entries = batch;
            for (const childEntry of entries) {
                if (!childEntry.name || childEntry.name === '.' || childEntry.name === '..' || childEntry.name.includes('/') || childEntry.name.includes('\\') || childEntry.name.includes('\0')) {
                    continue;
                }
                const childPath = basePath ? `${basePath}/${childEntry.name}` : childEntry.name;
                await readEntry(childEntry, childPath, results, depth + 1);
            }
        } while (entries.length > 0);
    }
}
export async function readFilesFromDataTransfer(dataTransfer) {
    const results = [];
    let rootDirName = null;
    if (dataTransfer.items) {
        // Snapshot entries synchronously before any await because browsers clear DataTransferItemList after the event turn.
        const pending = [];
        for (let i = 0; i < dataTransfer.items.length; i++) {
            const item = dataTransfer.items[i];
            if (item?.kind !== 'file')
                continue;
            const entry = item.webkitGetAsEntry?.();
            if (entry) {
                pending.push({ entry });
            }
            else {
                const file = item.getAsFile();
                if (file) {
                    pending.push({ file });
                }
            }
        }
        for (const item of pending) {
            if ('entry' in item) {
                const safeName = sanitizeRelativePath(item.entry.name);
                if (!safeName)
                    continue;
                if (item.entry.isDirectory && !rootDirName) {
                    rootDirName = safeName;
                }
                await readEntry(item.entry, safeName, results, 0);
            }
            else {
                const safeName = sanitizeRelativePath(item.file.name);
                if (safeName) {
                    results.push({ file: item.file, relativePath: safeName });
                }
            }
        }
    }
    else if (dataTransfer.files) {
        for (let i = 0; i < dataTransfer.files.length; i++) {
            const file = dataTransfer.files[i];
            if (file) {
                const safeName = sanitizeRelativePath(file.name);
                if (safeName) {
                    results.push({ file, relativePath: safeName });
                }
            }
        }
    }
    const gitignoreFileEntry = findGitignoreFile(results, rootDirName);
    return {
        files: results,
        hasGitignore: gitignoreFileEntry !== null,
        gitignorePatterns: null,
        rootDirName,
    };
}
export function supportsDirectoryUpload() {
    if (typeof document === 'undefined')
        return false;
    const input = document.createElement('input');
    return 'webkitdirectory' in input;
}
//# sourceMappingURL=directory.js.map