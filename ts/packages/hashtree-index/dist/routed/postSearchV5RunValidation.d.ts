import type { CID } from '@hashtree/core';
export declare function comparePostSearchV5Strings(left: string, right: string): number;
export declare function postSearchV5Object(value: unknown, label: string): Record<string, unknown>;
export declare function assertPostSearchV5ExactKeys(value: Record<string, unknown>, expected: readonly string[], label: string): void;
export declare function postSearchV5Integer(value: unknown, label: string): number;
export declare function postSearchV5PositiveInteger(value: unknown, label: string): number;
export declare function postSearchV5PositiveNumber(value: unknown, label: string): number;
export declare function postSearchV5BoundedNumber(value: unknown, minimum: number, maximum: number, label: string): number;
export declare function postSearchV5NonEmptyString(value: unknown, label: string): string;
export declare function assertPostSearchV5PublicCid(cid: CID, label: string): void;
export declare function equalPostSearchV5Bytes(left: Uint8Array, right: Uint8Array): boolean;
export declare function parsePostSearchV5JsonObject(raw: string, label: string): Record<string, unknown>;
export declare function parsePostSearchV5JsonArray(raw: string, label: string): unknown[];
//# sourceMappingURL=postSearchV5RunValidation.d.ts.map