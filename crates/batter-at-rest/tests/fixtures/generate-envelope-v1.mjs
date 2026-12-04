import { createCipheriv, createHmac, hkdfSync } from "node:crypto";
import { readFileSync } from "node:fs";

const frame = (value) => {
  const length = Buffer.alloc(2);
  length.writeUInt16BE(value.length);
  return Buffer.concat([length, value]);
};

const encrypt = (key, nonce, aad, plaintext) => {
  const cipher = createCipheriv("aes-256-gcm", key, nonce);
  cipher.setAAD(aad);
  return Buffer.concat([cipher.update(plaintext), cipher.final(), cipher.getAuthTag()]);
};

const sequence = (start, length) => Buffer.from(Array.from({ length }, (_, index) => start + index));
const text = (value) => Buffer.from(value, "utf8");
const masterKey = sequence(0x40, 32);
const dataKey = sequence(0x00, 32);
const payloadNonce = sequence(0xa0, 12);
const wrappingNonce = sequence(0xb0, 12);
const keyId = text("primary-2026");
const namespace = text("example-service");
const purpose = text("private-record");
const owner = text("account-42");
const resource = text("record-17");
const schema = text("record-bytes-v1");
const plaintext = text("Portable deterministic fixture\n");
const context = Buffer.concat([
  Buffer.from([1, 1]),
  frame(namespace),
  frame(purpose),
  frame(owner),
  frame(resource),
  frame(schema),
]);
const tenantContext = Buffer.concat([
  Buffer.from([1, 2]),
  frame(namespace),
  frame(text("external-token")),
  frame(owner),
  frame(text("token-v1")),
]);
const binaryTenant = Buffer.concat([Buffer.from([0x00, 0xff]), owner, Buffer.from([0x80])]);
const binaryTenantContext = Buffer.concat([
  Buffer.from([1, 2]),
  frame(namespace),
  frame(text("external-token")),
  frame(binaryTenant),
  frame(text("token-v1")),
]);
const descriptor = Buffer.concat([Buffer.from([1, 12]), payloadNonce]);
const hkdfInfo = Buffer.concat([
  text("ATRK"),
  Buffer.from([1, 3]),
  frame(namespace),
  frame(purpose),
]);
const wrappingKey = Buffer.from(
  hkdfSync(
    "sha256",
    masterKey,
    text("at-rest:envelope:v1:wrapping-key:salt"),
    hkdfInfo,
    32,
  ),
);
const binaryTenantHkdfInfo = Buffer.concat([
  text("ATRK"),
  Buffer.from([1, 3]),
  frame(namespace),
  frame(text("external-token")),
]);
const binaryTenantWrappingKey = Buffer.from(
  hkdfSync(
    "sha256",
    masterKey,
    text("at-rest:envelope:v1:wrapping-key:salt"),
    binaryTenantHkdfInfo,
    32,
  ),
);
const payloadAad = Buffer.concat([text("ATRA"), Buffer.from([1, 1]), frame(context)]);
const binaryTenantPayloadAad = Buffer.concat([
  text("ATRA"),
  Buffer.from([1, 1]),
  frame(binaryTenantContext),
]);
const wrappingAad = Buffer.concat([
  text("ATRA"),
  Buffer.from([2, 1]),
  frame(keyId),
  frame(payloadNonce),
  frame(context),
]);
const binaryTenantWrappingAad = Buffer.concat([
  text("ATRA"),
  Buffer.from([2, 1]),
  frame(keyId),
  frame(payloadNonce),
  frame(binaryTenantContext),
]);
const encryptedDataKey = encrypt(wrappingKey, wrappingNonce, wrappingAad, dataKey);
const binaryTenantEncryptedDataKey = encrypt(
  binaryTenantWrappingKey,
  wrappingNonce,
  binaryTenantWrappingAad,
  dataKey,
);
const body = encrypt(dataKey, payloadNonce, payloadAad, plaintext);
const binaryTenantBody = encrypt(dataKey, payloadNonce, binaryTenantPayloadAad, plaintext);
const wrappedKey = Buffer.concat([
  Buffer.from([keyId.length]),
  keyId,
  Buffer.from([wrappingNonce.length]),
  wrappingNonce,
  frame(encryptedDataKey),
]);
const binaryTenantWrappedKey = Buffer.concat([
  Buffer.from([keyId.length]),
  keyId,
  Buffer.from([wrappingNonce.length]),
  wrappingNonce,
  frame(binaryTenantEncryptedDataKey),
]);
const envelope = Buffer.concat([text("ATRE"), frame(descriptor), frame(wrappedKey)]);
const bodyLength = Buffer.alloc(4);
bodyLength.writeUInt32BE(body.length);
const sealedPayload = Buffer.concat([text("ATRS"), frame(envelope), bodyLength, body]);
const macKey = sequence(0x60, 32);
const macMessage = text("Portable deterministic MAC fixture\n");
const macTag = createHmac("sha256", macKey).update(macMessage).digest();
const macBinaryMessage = Buffer.concat([
  Buffer.from([0x00, 0xff, 0x80, 0xfe]),
  text("binary-mac-payload"),
  Buffer.from([0xc0, 0xaf, 0x00, 0xff]),
]);
const macBinaryTag = createHmac("sha256", macKey).update(macBinaryMessage).digest();
const macEmptyTag = createHmac("sha256", macKey).update(Buffer.alloc(0)).digest();
const macZeroTailMessage = text("zero-tail-mac-556");
const macZeroTailTag = createHmac("sha256", macKey).update(macZeroTailMessage).digest();
if (macZeroTailTag[macZeroTailTag.length - 1] !== 0) {
  throw new Error("macZeroTailTag must end in 0x00");
}
const macMultiblockMessage = text(
  "Portable multi-block HMAC-SHA256 fixture spanning past the 64-byte SHA-256 compression block boundary so trailing bytes are authenticated.\n",
);
if (macMultiblockMessage.length <= 72) {
  throw new Error("macMultiblockMessage must exceed 72 bytes");
}
const macMultiblockTag = createHmac("sha256", macKey).update(macMultiblockMessage).digest();
const macHkdfIkm = sequence(0x80, 32);
const macHkdfSalt = text("example-mac-salt");
const macHkdfInfo = text("example:identity-mac:v1");
const macHkdfKey = Buffer.from(hkdfSync("sha256", macHkdfIkm, macHkdfSalt, macHkdfInfo, 32));
const macHkdfTag = createHmac("sha256", macHkdfKey).update(macMessage).digest();
const macHkdfUnsaltedKey = Buffer.from(
  hkdfSync("sha256", macHkdfIkm, Buffer.alloc(0), macHkdfInfo, 32),
);
const macHkdfUnsaltedTag = createHmac("sha256", macHkdfUnsaltedKey).update(macMessage).digest();

const values = Object.entries({
  master_key: masterKey,
  data_key: dataKey,
  payload_nonce: payloadNonce,
  wrapping_nonce: wrappingNonce,
  key_id: keyId,
  plaintext,
  context,
  tenant_context: tenantContext,
  descriptor,
  wrapped_key: wrappedKey,
  envelope,
  body,
  sealed_payload: sealedPayload,
  binary_tenant: binaryTenant,
  binary_tenant_context: binaryTenantContext,
  binary_tenant_wrapped_key: binaryTenantWrappedKey,
  binary_tenant_body: binaryTenantBody,
  mac_key: macKey,
  mac_message: macMessage,
  mac_tag: macTag,
  mac_binary_message: macBinaryMessage,
  mac_binary_tag: macBinaryTag,
  mac_empty_tag: macEmptyTag,
  mac_zero_tail_message: macZeroTailMessage,
  mac_zero_tail_tag: macZeroTailTag,
  mac_multiblock_message: macMultiblockMessage,
  mac_multiblock_tag: macMultiblockTag,
  mac_hkdf_ikm: macHkdfIkm,
  mac_hkdf_salt: macHkdfSalt,
  mac_hkdf_info: macHkdfInfo,
  mac_hkdf_tag: macHkdfTag,
  mac_hkdf_unsalted_tag: macHkdfUnsaltedTag,
});
const header = "# Generated by generate-envelope-v1.mjs using only Node's standard crypto library.";
const generated = `${header}\n${values
  .map(([name, value]) => `${name}=${value.toString("hex")}`)
  .join("\n")}\n`;

if (process.argv.length === 2) {
  process.stdout.write(generated);
} else if (process.argv.length === 3 && process.argv[2] === "--check") {
  const fixture = readFileSync(new URL("./envelope-v1.txt", import.meta.url), "utf8");
  if (fixture !== generated) {
    throw new Error("envelope-v1.txt does not match the independent generator");
  }
  process.stdout.write("envelope-v1.txt matches the independent generator\n");
} else {
  throw new Error("usage: node generate-envelope-v1.mjs [--check]");
}
