import { type GitignorePattern } from './gitignore.js';
export interface FileWithPath {
    file: File;
    relativePath: string;
}
export interface DirectoryReadResult {
    files: FileWithPath[];
    hasGitignore: boolean;
    gitignorePatterns: GitignorePattern[] | null;
    rootDirName: string | null;
}
export declare function readFilesFromWebkitDirectory(files: FileList): DirectoryReadResult;
export declare function parseGitignoreFromFile(file: File): Promise<GitignorePattern[]>;
export declare function findGitignoreFile(files: FileWithPath[], rootDirName: string | null): FileWithPath | null;
export declare function applyGitignoreFilter(files: FileWithPath[], patterns: GitignorePattern[], includeDefaults?: boolean): {
    included: FileWithPath[];
    excluded: FileWithPath[];
};
export declare function applyDefaultIgnoreFilter(files: FileWithPath[]): {
    included: FileWithPath[];
    excluded: FileWithPath[];
};
export declare function hasDirectoryItems(dataTransfer: DataTransfer): boolean;
export declare function readFilesFromDataTransfer(dataTransfer: DataTransfer): Promise<DirectoryReadResult>;
export declare function supportsDirectoryUpload(): boolean;
//# sourceMappingURL=directory.d.ts.map