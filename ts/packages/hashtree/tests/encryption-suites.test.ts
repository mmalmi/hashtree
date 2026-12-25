import { describe, expect, it } from 'vitest';
import { encode } from '@msgpack/msgpack';
import {
  HashTree, MemoryStore, LinkType, encryptObject, decryptObject, encryptionMode,
  nhashEncode, nhashDecode, encodeTreeNode, decodeTreeNode, fromHex, toHex,
  encryptKeyForLink, decryptKeyFromLink, generateLinkKey,
  type EncryptionMode,
} from '../src/index.js';
import { decryptRootNodeOrBlob } from '../src/encrypted.js';

const modes: EncryptionMode[] = ['legacy-chk', 'chk-v1', 'rnd-v1'];
const data = new TextEncoder().encode('A file spanning several chunks.');

describe.each(modes)('%s compatibility', mode => {
  it('reads chunked writes, streams and ranges through the default reader', async () => {
    const store = new MemoryStore();
    const writer = new HashTree({ store, chunkSize: 7, encryptionMode: mode });
    const reader = new HashTree({ store });
    const { cid } = await writer.putFile(data);
    expect(encryptionMode(cid.key!)).toBe(mode);
    expect(nhashDecode(nhashEncode(cid))).toEqual(cid);
    expect(await reader.readFile(cid)).toEqual(data);
    expect(await reader.readFileRange(cid, 5, 23)).toEqual(data.slice(5, 23));
    const chunks: number[] = [];
    for await (const chunk of reader.readFileStream(cid)) chunks.push(...chunk);
    expect(Uint8Array.from(chunks)).toEqual(data);
    const stream = writer.createStream();
    await stream.append(data.slice(0, 12));
    await stream.append(data.slice(12));
    const streamed = await stream.finalize();
    expect(encryptionMode(streamed.key!)).toBe(mode);
    expect(await reader.readFile(streamed)).toEqual(data);
    const patched = await reader.writeAt(cid, 6, Uint8Array.of(97, 98, 99));
    const expected = data.slice(); expected.set([97, 98, 99], 6);
    expect(await reader.readFile(patched)).toEqual(expected);
    expect(encryptionMode(patched.key!)).toBe(mode === 'rnd-v1' ? mode : 'chk-v1');
  });
});

it('defaults to versioned CHK and traverses a mixed, fanned-out directory', async () => {
  const store = new MemoryStore();
  const tree = new HashTree({ store, maxLinks: 2 });
  const entries = [];
  for (const mode of modes) {
    const file = await new HashTree({ store, encryptionMode: mode }).putFile(data);
    entries.push({ name: mode, ...file, type: LinkType.Blob });
  }
  entries.push({ name: 'plain', ...await tree.putFile(data, { unencrypted: true }), type: LinkType.Blob });
  const root = await tree.putDirectory(entries);
  expect(encryptionMode(root.cid.key!)).toBe('chk-v1');
  for (const entry of await tree.listDirectory(root.cid)) expect(await tree.readFile(entry.cid)).toEqual(data);
  const random = await new HashTree({ store, encryptionMode: 'rnd-v1' }).putDirectory(entries);
  const edited = await tree.setEntry(random.cid, [], 'added', entries[0].cid, data.length, LinkType.Blob);
  expect(encryptionMode(edited.key!)).toBe('rnd-v1');
});

it('matches the randomized vector and rejects tampering and unsupported suites', async () => {
  const key = new Uint8Array(33).fill(2);
  const ciphertext = fromHex('000102030405060708090a0b216d8e96be582844fc3a4e2a23eecfbe1a29cd5b6b');
  expect(new TextDecoder().decode(await decryptObject(ciphertext, key))).toBe('hello');
  ciphertext[12] ^= 1;
  await expect(decryptObject(ciphertext, key)).rejects.toThrow();
  const a = await encryptObject(data, 'rnd-v1');
  const b = await encryptObject(data, 'rnd-v1');
  expect(toHex(a.ciphertext)).not.toBe(toHex(b.ciphertext));
  const plaintextTree = encodeTreeNode({ type: LinkType.Dir, links: [] });
  await expect(decryptRootNodeOrBlob(plaintextTree, key)).rejects.toThrow();
  for (const invalid of [new Uint8Array(31), new Uint8Array(33).fill(5)]) {
    await expect(decryptRootNodeOrBlob(plaintextTree, invalid)).rejects.toThrow();
    expect(() => nhashEncode({ hash: new Uint8Array(32), key: invalid })).toThrow();
    expect(() => decodeTreeNode(encode({ l: [{ h: new Uint8Array(32), k: invalid, s: 0, t: 0 }], t: 2 }))).toThrow();
  }
});

it('matches compressed leaf spec vectors, enforces bounds, and rejects compressed tree links', async () => {
  const expected = new TextEncoder().encode('hello hello hello hello hello hello hello hello');
  const chkKey = fromHex('033b5a6262aa129244644e8ce77744dd42d99838642cb52d5e2c3efe0761db9ab7');
  const chkCt = fromHex('979b95402c9eb35316c7a5173276f6d55b2f4b37d8ba7b9857b583');
  expect(encryptionMode(chkKey)).toBe('chk-deflate-v1');
  expect(await decryptObject(chkCt, chkKey, { expectedSize: expected.length })).toEqual(expected);
  expect(await decryptObject(chkCt, chkKey)).toEqual(expected);

  const rndKey = new Uint8Array(33).fill(4);
  const rndCt = fromHex('000102030405060708090a0bf0ccdeb85d379ab8c1a33824d3ba52af95a8aeec6a0ef8a5d1727a');
  expect(encryptionMode(rndKey)).toBe('rnd-deflate-v1');
  expect(await decryptObject(rndCt, rndKey, { expectedSize: expected.length })).toEqual(expected);

  await expect(decryptObject(chkCt, chkKey, { expectedSize: expected.length - 1 })).rejects.toThrow();
  await expect(decryptObject(chkCt, chkKey, { expectedSize: expected.length + 1 })).rejects.toThrow();
  await expect(decryptObject(chkCt, chkKey, { maxSize: expected.length - 1 })).rejects.toThrow();

  // Compressed key on a non-Blob link must be rejected by codec
  expect(() => encodeTreeNode({
    type: LinkType.Dir,
    links: [{ hash: new Uint8Array(32), name: 'sub', size: 0, key: chkKey, type: LinkType.Dir }],
  })).toThrow();

  // Leaf compression writer keeps manifests uncompressed and supports ranges/streams/patch
  const store = new MemoryStore();
  const writer = new HashTree({ store, chunkSize: 4096, compress: true });
  const reader = new HashTree({ store });
  const bundle = new TextEncoder().encode("export const x = 'compressible bundle payload';\n".repeat(300));
  const { cid: fileCid, size } = await writer.putFile(bundle);
  expect(size).toBe(bundle.length);
  expect(encryptionMode(fileCid.key!)).toBe('chk-v1');
  const fileNode = (await reader.getTreeNode(fileCid))!;
  expect(fileNode.links.length).toBeGreaterThan(1);
  for (const link of fileNode.links) {
    expect(encryptionMode(link.key!)).toBe('chk-deflate-v1');
  }
  expect(await reader.readFile(fileCid)).toEqual(bundle);
  expect(await reader.readFileRange(fileCid, 123, 5000)).toEqual(bundle.slice(123, 5000));
  const streamed: number[] = [];
  for await (const chunk of reader.readFileStream(fileCid)) streamed.push(...chunk);
  expect(Uint8Array.from(streamed)).toEqual(bundle);

  // Tiny payload falls back to chk-v1
  const tiny = new TextEncoder().encode('tiny payload');
  const tinyFile = await writer.putFile(tiny);
  expect(encryptionMode(tinyFile.cid.key!)).toBe('chk-v1');

  // Single-chunk compressible payload emits chk-deflate-v1 leaf and is never decoded as a tree node
  const single = new TextEncoder().encode('single chunk compressible\n'.repeat(120));
  const singleFile = await writer.putFile(single);
  expect(encryptionMode(singleFile.cid.key!)).toBe('chk-deflate-v1');
  expect(await reader.getTreeNode(singleFile.cid)).toBeNull();
  expect(await reader.readFile(singleFile.cid)).toEqual(single);

  // 32-byte link secret rejected for compressed key
  expect(() => encryptKeyForLink(singleFile.cid.key!, generateLinkKey(32))).toThrow();
});

it('wraps both key formats without truncating suite bytes', async () => {
  for (const mode of modes) {
    const { key } = await encryptObject(data, mode);
    const secret = generateLinkKey(key.length as 32 | 33);
    const masked = encryptKeyForLink(key, secret);
    expect(masked.length).toBe(key.length);
    expect(await decryptKeyFromLink(masked, secret)).toEqual(key);
  }
  expect(generateLinkKey()).toHaveLength(33);
});

it('keeps a 32-byte sharing link readable after a CHK root update', async () => {
  const secret = generateLinkKey(32);
  const root = await encryptObject(data);
  const masked = encryptKeyForLink(root.key, secret);
  const recovered = await decryptKeyFromLink(masked, secret);
  expect(encryptionMode(recovered!)).toBe('legacy-chk');
  expect(await decryptObject(root.ciphertext, recovered!)).toEqual(data);
  const random = await encryptObject(data, 'rnd-v1');
  expect(() => encryptKeyForLink(random.key, secret)).toThrow();
});

it('reads and patches a file with individually encrypted and plaintext chunks', async () => {
  const store = new MemoryStore();
  const tree = new HashTree({ store });
  const links = [];
  for (const [i, mode] of [undefined, ...modes].entries()) {
    const part = Uint8Array.of(i, i);
    const writer = new HashTree({ store, encryptionMode: mode });
    const { cid, size } = await writer.putFile(part, { unencrypted: !mode });
    links.push({ ...cid, size, type: LinkType.Blob });
  }
  const manifest = encodeTreeNode({ type: LinkType.File, links });
  const expected = Uint8Array.of(0, 0, 1, 1, 2, 2, 3, 3);
  for (const unencrypted of [false, true]) {
    const { cid } = await tree.putFile(manifest, { unencrypted });
    expect(await tree.readFile(cid)).toEqual(expected);
    expect(await tree.readFileRange(cid, 1, 7)).toEqual(expected.slice(1, 7));
    const bytes = [];
    for await (const chunk of tree.readFileStream(cid, { offset: 1 })) bytes.push(...chunk);
    expect(Uint8Array.from(bytes)).toEqual(expected.slice(1));
    const patched = await tree.writeAt(cid, 1, new Uint8Array(6).fill(9));
    expect(await tree.readFile(patched)).toEqual(Uint8Array.of(0, 9, 9, 9, 9, 9, 9, 3));
    const updated = (await tree.getTreeNode(patched))!;
    expect(updated.links[0].key).toBeUndefined();
    expect(encryptionMode(updated.links[3].key!)).toBe('rnd-v1');
  }
});
