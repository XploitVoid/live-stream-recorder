// lib/secret-store.js — Shared AES-256-GCM encryption helpers for secrets at rest.

const crypto = require('crypto');
const fs = require('fs');
const { atomicWriteFileSync } = require('./utils/paths');
const { dataPath } = require('./data-dir');

const ENC_PREFIX = 'enc:v1:';

let cachedKeySecret = null;
let cachedKey = null;

function getEncryptionKey({ createIfMissing = true } = {}) {
  const secret = process.env.ACCOUNTS_SECRET || '';
  if (secret) {
    if (cachedKey && cachedKeySecret === secret) return cachedKey;
    cachedKey = crypto.scryptSync(secret, 'tiktok-live-recorder-accounts-v1', 32);
    cachedKeySecret = secret;
    return cachedKey;
  }

  const keyFile = dataPath('.accounts.key');
  try {
    if (fs.existsSync(keyFile)) {
      const hex = fs.readFileSync(keyFile, 'utf8').trim();
      if (/^[0-9a-f]{64}$/i.test(hex)) {
        return Buffer.from(hex, 'hex');
      }
      // Do NOT overwrite an existing invalid/unreadable keyfile — preserve it for recovery.
      console.error('[accounts] existing .accounts.key is invalid; refusing to overwrite it');
      return null;
    }
    if (!createIfMissing) return null;
    const key = crypto.randomBytes(32);
    atomicWriteFileSync(keyFile, key.toString('hex') + '\n', { encoding: 'utf8', mode: 0o600 });
    return key;
  } catch (e) {
    console.warn('[accounts] keyfile unavailable, credentials will not be encrypted at rest:', e.message);
    return null;
  }
}

function encryptField(plaintext) {
  if (!plaintext) return '';
  if (plaintext.startsWith(ENC_PREFIX)) return plaintext;
  const key = getEncryptionKey();
  if (!key) {
    throw new Error('Account encryption key unavailable (.accounts.key invalid or unwritable) — refusing to store credentials in plaintext');
  }
  const iv = crypto.randomBytes(12);
  const cipher = crypto.createCipheriv('aes-256-gcm', key, iv);
  const encrypted = Buffer.concat([cipher.update(plaintext, 'utf8'), cipher.final()]);
  const tag = cipher.getAuthTag();
  return `${ENC_PREFIX}${iv.toString('hex')}:${tag.toString('hex')}:${encrypted.toString('hex')}`;
}

function decryptField(value) {
  if (typeof value !== 'string' || !value) return '';
  if (!value.startsWith(ENC_PREFIX)) return value; // legacy plaintext compatibility
  const key = getEncryptionKey({ createIfMissing: false });
  if (!key) return '';
  try {
    const parts = value.slice(ENC_PREFIX.length).split(':');
    if (parts.length !== 3) return '';
    const [ivHex, tagHex, dataHex] = parts;
    if (
      ivHex.length !== 24 ||
      tagHex.length !== 32 ||
      !/^[0-9a-f]+$/i.test(ivHex) ||
      !/^[0-9a-f]+$/i.test(tagHex) ||
      !/^[0-9a-f]*$/i.test(dataHex)
    ) {
      return '';
    }
    const iv = Buffer.from(ivHex, 'hex');
    const tag = Buffer.from(tagHex, 'hex');
    if (iv.length !== 12 || tag.length !== 16) return '';
    const data = Buffer.from(dataHex, 'hex');
    const decipher = crypto.createDecipheriv('aes-256-gcm', key, iv);
    decipher.setAuthTag(tag);
    return Buffer.concat([decipher.update(data), decipher.final()]).toString('utf8');
  } catch (e) {
    console.warn('[accounts] failed to decrypt credential:', e.message);
    return '';
  }
}

module.exports = {
  ENC_PREFIX,
  getEncryptionKey,
  encryptField,
  decryptField,
};
