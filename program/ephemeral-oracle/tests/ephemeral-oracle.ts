import * as anchor from "@coral-xyz/anchor";
import { Program, web3 } from "@coral-xyz/anchor";
import { ed25519 } from "@noble/curves/ed25519";
import { secp256k1 } from "@noble/curves/secp256k1";
import { keccak_256 } from "@noble/hashes/sha3";
import { strict as assert } from "assert";
import { EphemeralOracle } from "../target/types/ephemeral_oracle";

const PYTH_STORAGE = new web3.PublicKey("3rdJbqfnagQ4yx9HXJViD4zc4xpiSqmFsKpPuSCQVyQL");
const STORK_CONFIG = new web3.PublicKey("2Fp5dQCk7zNGxyFjKifxU79YYD1UJrQnT2YBwVoK4npa");
const ED25519_PROGRAM = new web3.PublicKey("Ed25519SigVerify111111111111111111111111111");
const PRICE_UPDATE_V3_DISC = Buffer.from([234, 161, 14, 36, 172, 239, 15, 232]);
const PUBLISH_TIME_MS_OFFSET = 133;
const EXTENDED_LEN = 141;

const SOLANA_FORMAT_MAGIC = 2_182_742_457;
const PAYLOAD_FORMAT_MAGIC = 2_479_346_549;

// Must match tests/fixtures/pyth_storage.json and tests/fixtures/stork_config.json.
const PYTH_ACTIVE_PRIV = new Uint8Array(32).fill(1);
const PYTH_EXPIRED_PRIV = new Uint8Array(32).fill(2);
const PYTH_UNTRUSTED_PRIV = new Uint8Array(32).fill(9);
const STORK_PRIV = new Uint8Array(32).fill(3);
const STORK_EVM_PUBKEY = keccak_256(secp256k1.getPublicKey(STORK_PRIV, false).slice(1)).slice(12);

function encodePythPayload(
  timestampUs: bigint,
  channelId: number,
  feeds: { feedId: number; price: bigint; exponent?: number; sourceUs?: bigint }[]
): Buffer {
  const parts: Buffer[] = [];
  const header = Buffer.alloc(14);
  header.writeUInt32LE(PAYLOAD_FORMAT_MAGIC, 0);
  header.writeBigUInt64LE(timestampUs, 4);
  header.writeUInt8(channelId, 12);
  header.writeUInt8(feeds.length, 13);
  parts.push(header);
  for (const feed of feeds) {
    const row = Buffer.alloc(27);
    row.writeUInt32LE(feed.feedId, 0);
    row.writeUInt8(3, 4); // Price, Exponent, and FeedUpdateTimestamp
    row.writeUInt8(0, 5); // PriceFeedProperty::Price
    row.writeBigInt64LE(feed.price, 6);
    row.writeUInt8(4, 14); // Exponent
    row.writeInt16LE(feed.exponent ?? -8, 15);
    row.writeUInt8(12, 17); // FeedUpdateTimestamp
    row.writeUInt8(1, 18); // Present timestamp
    row.writeBigUInt64LE(feed.sourceUs ?? timestampUs, 19);
    parts.push(row);
  }
  return Buffer.concat(parts);
}

function signPythMessage(payload: Buffer, privKey: Uint8Array): Buffer {
  const pubkey = ed25519.getPublicKey(privKey);
  const sig = ed25519.sign(payload, privKey);
  const out = Buffer.alloc(102 + payload.length);
  out.writeUInt32LE(SOLANA_FORMAT_MAGIC, 0);
  Buffer.from(sig).copy(out, 4);
  Buffer.from(pubkey).copy(out, 68);
  out.writeUInt16LE(payload.length, 100);
  payload.copy(out, 102);
  return out;
}

/** Builds a zero-copy Ed25519 precompile ix pointing into `updatePythFeeds` at `targetIxIndex`. */
function buildEd25519Ix(message: Buffer, targetIxIndex: number): web3.TransactionInstruction {
  const data = Buffer.alloc(16);
  data.writeUInt8(1, 0);
  const start = 12; // Anchor discriminator and Borsh message length.
  data.writeUInt16LE(start + 4, 2);
  data.writeUInt16LE(targetIxIndex, 4);
  data.writeUInt16LE(start + 68, 6);
  data.writeUInt16LE(targetIxIndex, 8);
  data.writeUInt16LE(start + 102, 10);
  data.writeUInt16LE(message.readUInt16LE(100), 12);
  data.writeUInt16LE(targetIxIndex, 14);
  return new web3.TransactionInstruction({
    programId: ED25519_PROGRAM,
    keys: [],
    data,
  });
}

function signStorkUpdate(
  symbol: string,
  bump: number,
  timestampNs: bigint,
  quantizedValue: bigint,
  privKey: Uint8Array = STORK_PRIV
) {
  const evmPub = keccak_256(secp256k1.getPublicKey(privKey, false).slice(1)).slice(12);
  const encodedAssetId = keccak_256(Buffer.from(symbol, "utf8"));
  const merkleRoot = Buffer.alloc(32, 0xaa);
  const algHash = Buffer.alloc(32, 0xbb);

  const preimage = Buffer.alloc(180);
  Buffer.from(evmPub).copy(preimage, 0);
  Buffer.from(encodedAssetId).copy(preimage, 20);
  preimage.writeBigUInt64BE(timestampNs, 76);

  // Sign-extended 32-byte big-endian int256
  let v128 = quantizedValue;
  if (v128 < 0n) {
    preimage.fill(0xff, 84, 100);
    v128 = (1n << 128n) + v128;
  }
  const hi = v128 >> 64n;
  const lo = v128 & ((1n << 64n) - 1n);
  preimage.writeBigUInt64BE(hi, 100);
  preimage.writeBigUInt64BE(lo, 108);
  merkleRoot.copy(preimage, 116);
  algHash.copy(preimage, 148);

  const msgHash = keccak_256(preimage);
  const eip191 = Buffer.concat([Buffer.from("\x19Ethereum Signed Message:\n32", "utf8"), Buffer.from(msgHash)]);
  const digest = keccak_256(eip191);
  const sig = secp256k1.sign(digest, privKey, { prehash: false });
  const compact = sig.toCompactRawBytes();
  return {
    symbol,
    bump,
    price: {
      timestampNs: new anchor.BN(timestampNs.toString()),
      quantizedValue: new anchor.BN(quantizedValue.toString()),
      publisherMerkleRoot: Array.from(merkleRoot),
      valueComputeAlgHash: Array.from(algHash),
      r: Array.from(compact.slice(0, 32)),
      s: Array.from(compact.slice(32, 64)),
      v: 27 + sig.recovery,
    },
  };
}

describe("ephemeral-oracle", () => {
  anchor.setProvider(anchor.AnchorProvider.env());
  const provider = anchor.getProvider() as anchor.AnchorProvider;
  const program = anchor.workspace.EphemeralOracle as Program<EphemeralOracle>;

  const [storkSolFeed, storkSolBump] = web3.PublicKey.findProgramAddressSync(
    [Buffer.from("price_feed"), Buffer.from("stork-oracle"), Buffer.from("SOLUSD")],
    program.programId
  );
  // Preloaded 134-byte legacy feed fixture matching mainnet/devnet ENYweb...jPu.
  const [pythSolFeed, pythSolBump] = web3.PublicKey.findProgramAddressSync(
    [Buffer.from("price_feed"), Buffer.from("pyth-lazer"), Buffer.from("6")],
    program.programId
  );
  const [pythBtcFeed, pythBtcBump] = web3.PublicKey.findProgramAddressSync(
    [Buffer.from("price_feed"), Buffer.from("pyth-lazer"), Buffer.from("1")],
    program.programId
  );
  // Preloaded 134-byte feed that stays at its original size on the ER.
  const [pythEthFeed, pythEthBump] = web3.PublicKey.findProgramAddressSync(
    [Buffer.from("price_feed"), Buffer.from("pyth-lazer"), Buffer.from("2")],
    program.programId
  );

  async function sendAndConfirmExpectError(
    tx: web3.Transaction,
    expectedErrorName: string
  ) {
    const block = await provider.connection.getLatestBlockhash("confirmed");
    tx.feePayer = provider.publicKey;
    tx.recentBlockhash = block.blockhash;
    const signed = await provider.wallet.signTransaction(tx);
    const sig = await provider.connection.sendRawTransaction(signed.serialize(), {
      skipPreflight: true,
    });
    const { value } = await provider.connection.confirmTransaction(
      { ...block, signature: sig },
      "confirmed"
    );
    const idlErr = program.idl.errors?.find(({ name }) => name === expectedErrorName);
    assert.ok(idlErr, `missing IDL error ${expectedErrorName}`);
    assert.ok(value.err, `expected failure ${expectedErrorName}, got success`);
    const errJson = JSON.stringify(value.err);
    assert.ok(
      errJson.includes(`"Custom":${idlErr.code}`),
      `expected custom error ${expectedErrorName} (${idlErr.code}), got ${errJson}`
    );
  }

  async function sendPythBatch(
    message: Buffer,
    feeds: { pubkey: web3.PublicKey; feedId: number; bump: number }[]
  ) {
    const sorted = [...feeds].sort((a, b) => Buffer.compare(a.pubkey.toBuffer(), b.pubkey.toBuffer()));
    const edIx = buildEd25519Ix(message, 1);
    const updateIx = await program.methods
      .updatePythFeeds({
        message,
        targets: sorted.map(({ feedId, bump }) => ({ feedId, bump })),
        ed25519InstructionIndex: 0,
      })
      .accounts({
        payer: provider.publicKey,
        pythStorage: PYTH_STORAGE,
        instructionsSysvar: web3.SYSVAR_INSTRUCTIONS_PUBKEY,
      })
      .remainingAccounts(sorted.map(({ pubkey }) => ({ pubkey, isSigner: false, isWritable: true })))
      .instruction();

    const tx = new web3.Transaction().add(edIx, updateIx);
    return provider.sendAndConfirm(tx, [], { preflightCommitment: "confirmed", commitment: "confirmed" });
  }

  it("initializes 144-byte Pyth BTC and Stork SOL feeds", async () => {
    await program.methods
      .initializePriceFeed("stork-oracle", "SOLUSD", Array.from(storkSolFeed.toBytes()), 18)
      .accounts({ payer: provider.publicKey })
      .rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });

    await program.methods
      .initializePriceFeed("pyth-lazer", "1", Array.from(pythBtcFeed.toBytes()), 8)
      .accounts({ payer: provider.publicKey })
      .rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });

    const btcAccount = await provider.connection.getAccountInfo(pythBtcFeed, "confirmed");
    assert.ok(btcAccount);
    assert.equal(btcAccount.data.length, 144);
    assert.deepEqual(btcAccount.data.subarray(0, 8), PRICE_UPDATE_V3_DISC);
    const btc = program.coder.accounts.decode("priceUpdateV3", btcAccount.data);
    assert.equal(btc.priceMessage.publishTime.toString(), "0");

    const sample = await program.methods.sample().accounts({ priceUpdate: pythBtcFeed }).instruction();
    await sendAndConfirmExpectError(new web3.Transaction().add(sample), "priceNotPublished");
  });

  it("updates a legacy 134-byte feed without breaking PriceUpdateV2 / IDL readers, then resizes it to 144 bytes for ms timestamps", async () => {
    const beforeResize = await provider.connection.getAccountInfo(pythSolFeed, "confirmed");
    assert.ok(beforeResize);
    assert.equal(beforeResize.data.length, 134);
    assert.equal(beforeResize.data[133], 0x55);

    // 1. Verified Pyth batch updates both the 134B legacy SOL feed and 144B BTC feed atomically.
    const nowMs = BigInt(Date.now());
    const t0Us = nowMs * 1_000n;
    const msg0 = signPythMessage(
      encodePythPayload(t0Us, 2, [
        { feedId: 6, price: 18_500_000_000n },
        { feedId: 1, price: 9_600_000_000_000n },
      ]),
      PYTH_ACTIVE_PRIV
    );
    await sendPythBatch(
      msg0,
      [
        { pubkey: pythSolFeed, feedId: 6, bump: pythSolBump },
        { pubkey: pythBtcFeed, feedId: 1, bump: pythBtcBump },
      ]
    );

    const solAfterLegacyWrite = await provider.connection.getAccountInfo(pythSolFeed, "confirmed");
    assert.ok(solAfterLegacyWrite);
    assert.equal(solAfterLegacyWrite.data.length, 134);
    const decodedSolLegacy = program.coder.accounts.decode("priceUpdateV3", solAfterLegacyWrite.data);
    assert.equal(decodedSolLegacy.priceMessage.price.toString(), "18500000000");
    assert.equal(decodedSolLegacy.priceMessage.publishTime.toString(), (nowMs / 1000n).toString());

    const btcAfterWrite = await provider.connection.getAccountInfo(pythBtcFeed, "confirmed");
    assert.ok(btcAfterWrite);
    assert.equal(btcAfterWrite.data.length, 144);
    assert.equal(btcAfterWrite.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), nowMs);

    // Adopting Pyth's signed exponent avoids underflowing sub-1e-8 feeds stored with exponent 8.
    const adoptedMs = nowMs + 10n;
    const msgAdoptedExp = signPythMessage(
      encodePythPayload(adoptedMs * 1_000n, 2, [{ feedId: 1, price: 214n, exponent: -12 }]),
      PYTH_ACTIVE_PRIV
    );
    await sendPythBatch(msgAdoptedExp, [{ pubkey: pythBtcFeed, feedId: 1, bump: pythBtcBump }]);
    const btcAdopted = program.coder.accounts.decode(
      "priceUpdateV3",
      (await provider.connection.getAccountInfo(pythBtcFeed, "confirmed"))!.data
    );
    assert.equal(btcAdopted.priceMessage.price.toString(), "214");
    assert.equal(btcAdopted.priceMessage.exponent, 12);

    // Consumer `sample()` (`PriceUpdateV2::try_deserialize_unchecked`) works on 134B feed.
    await program.methods.sample().accounts({ priceUpdate: pythSolFeed }).rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });

    // 2. Resize 134B SOL feed in-place to 144B; PDA, price, and PriceUpdateV2 layout are preserved.
    await program.methods
      .resizePriceFeed("pyth-lazer", "6")
      .accounts({ payer: provider.publicKey })
      .rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });

    const solAfterResize = await provider.connection.getAccountInfo(pythSolFeed, "confirmed");
    assert.ok(solAfterResize);
    assert.equal(solAfterResize.data.length, 144);
    assert.equal(solAfterResize.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), 0n);
    const decodedAfterResize = program.coder.accounts.decode("priceUpdateV3", solAfterResize.data);
    assert.equal(decodedAfterResize.priceMessage.price.toString(), "18500000000");

    // 3. Sub-second updates within the SAME whole second advance `publish_time_ms` and reject older replays.
    const sameSecondBaseMs = (nowMs / 1000n) * 1000n + 200n;
    const msgSub1 = signPythMessage(
      encodePythPayload(sameSecondBaseMs * 1_000n, 2, [{ feedId: 6, price: 18_510_000_000n }]),
      PYTH_ACTIVE_PRIV
    );
    await sendPythBatch(msgSub1, [{ pubkey: pythSolFeed, feedId: 6, bump: pythSolBump }]);

    let solInfo = await provider.connection.getAccountInfo(pythSolFeed, "confirmed");
    assert.ok(solInfo);
    assert.equal(solInfo.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), sameSecondBaseMs);
    assert.equal(
      program.coder.accounts.decode("priceUpdateV3", solInfo.data).priceMessage.price.toString(),
      "18510000000"
    );

    // +50ms later in the same second MUST update.
    const msgSub2 = signPythMessage(
      encodePythPayload((sameSecondBaseMs + 50n) * 1_000n, 2, [{ feedId: 6, price: 18_525_000_000n }]),
      PYTH_ACTIVE_PRIV
    );
    await sendPythBatch(msgSub2, [{ pubkey: pythSolFeed, feedId: 6, bump: pythSolBump }]);

    solInfo = await provider.connection.getAccountInfo(pythSolFeed, "confirmed");
    assert.ok(solInfo);
    assert.equal(solInfo.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), sameSecondBaseMs + 50n);
    assert.equal(
      program.coder.accounts.decode("priceUpdateV3", solInfo.data).priceMessage.price.toString(),
      "18525000000"
    );

    // A newer delivery can carry an older source timestamp. Neither an older
    // observation nor a different value at the accepted timestamp may overwrite.
    const msgStale = signPythMessage(
      encodePythPayload((sameSecondBaseMs + 75n) * 1_000n, 2, [{
        feedId: 6, price: 10_000_000_000n, sourceUs: (sameSecondBaseMs + 25n) * 1_000n,
      }]),
      PYTH_ACTIVE_PRIV
    );
    await sendPythBatch(msgStale, [{ pubkey: pythSolFeed, feedId: 6, bump: pythSolBump }]);
    const sameTimestamp = signPythMessage(
      encodePythPayload((sameSecondBaseMs + 50n) * 1_000n, 2, [{ feedId: 6, price: 10_000_000_000n }]),
      PYTH_ACTIVE_PRIV
    );
    await sendPythBatch(sameTimestamp, [{ pubkey: pythSolFeed, feedId: 6, bump: pythSolBump }]);


    solInfo = await provider.connection.getAccountInfo(pythSolFeed, "confirmed");
    assert.ok(solInfo);
    assert.equal(solInfo.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), sameSecondBaseMs + 50n);
    assert.equal(
      program.coder.accounts.decode("priceUpdateV3", solInfo.data).priceMessage.price.toString(),
      "18525000000"
    );

    // Existing PriceUpdateV2 consumer (`sample`) STILL works on the 144B feed with ms trailer.
    await program.methods.sample().accounts({ priceUpdate: pythSolFeed }).rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });
  });

  it("verifies Stork secp256k1 signatures on-chain and writes quantized price + ms timestamp", async () => {
    const tsMs = BigInt(Date.now());
    const tsNs = tsMs * 1_000_000n + 123_456n;
    const quantized18 = 185_250_000_000_000_000_000n; // $185.25 * 10^18 -> stored as 185_250_000_000_000
    const update = signStorkUpdate("SOLUSD", storkSolBump, tsNs, quantized18);

    await program.methods
      .updateStorkFeeds([update])
      .accounts({
        payer: provider.publicKey,
        storkConfig: STORK_CONFIG,
      })
      .remainingAccounts([{ pubkey: storkSolFeed, isSigner: false, isWritable: true }])
      .rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });

    const info = await provider.connection.getAccountInfo(storkSolFeed, "confirmed");
    assert.ok(info);
    assert.equal(info.data.length, 144);
    assert.equal(info.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), tsMs);
    const decoded = program.coder.accounts.decode("priceUpdateV3", info.data);
    assert.equal(decoded.priceMessage.price.toString(), "185250000000000");
    assert.equal(decoded.priceMessage.exponent, 12);

    // A nonzero value below the feed's precision must not replace the last price with zero.
    const belowPrecision = signStorkUpdate("SOLUSD", storkSolBump, tsNs + 1_000_000n, 1n);
    const updateIx = await program.methods
      .updateStorkFeeds([belowPrecision])
      .accounts({ payer: provider.publicKey, storkConfig: STORK_CONFIG })
      .remainingAccounts([{ pubkey: storkSolFeed, isSigner: false, isWritable: true }])
      .instruction();
    await sendAndConfirmExpectError(new web3.Transaction().add(updateIx), "priceOutOfRange");
    const after = await provider.connection.getAccountInfo(storkSolFeed, "confirmed");
    assert.deepEqual(after?.data, info.data);

    await program.methods.sample().accounts({ priceUpdate: storkSolFeed }).rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });
  });

  it("rejects untrusted Pyth signers, expired signers, bad Stork signatures, future timestamps, and rolls back invalid batches atomically", async () => {
    const nowUs = BigInt(Date.now()) * 1_000n;
    const solBefore = (await provider.connection.getAccountInfo(pythSolFeed, "confirmed"))!.data;
    const btcBefore = (await provider.connection.getAccountInfo(pythBtcFeed, "confirmed"))!.data;

    // 1. Untrusted Pyth signer
    const untrustedMsg = signPythMessage(
      encodePythPayload(nowUs + 500_000n, 2, [{ feedId: 6, price: 99_999n }]),
      PYTH_UNTRUSTED_PRIV
    );
    const txUntrusted = new web3.Transaction().add(
      buildEd25519Ix(untrustedMsg, 1),
      await program.methods
        .updatePythFeeds({ message: untrustedMsg, targets: [{ feedId: 6, bump: pythSolBump }], ed25519InstructionIndex: 0 })
        .accounts({
          payer: provider.publicKey,
          pythStorage: PYTH_STORAGE,
          instructionsSysvar: web3.SYSVAR_INSTRUCTIONS_PUBKEY,
        })
        .remainingAccounts([{ pubkey: pythSolFeed, isSigner: false, isWritable: true }])
        .instruction()
    );
    await sendAndConfirmExpectError(txUntrusted, "untrustedSigner");

    // 2. Expired Pyth signer
    const expiredMsg = signPythMessage(
      encodePythPayload(nowUs + 500_000n, 2, [{ feedId: 6, price: 99_999n }]),
      PYTH_EXPIRED_PRIV
    );
    const txExpired = new web3.Transaction().add(
      buildEd25519Ix(expiredMsg, 1),
      await program.methods
        .updatePythFeeds({ message: expiredMsg, targets: [{ feedId: 6, bump: pythSolBump }], ed25519InstructionIndex: 0 })
        .accounts({
          payer: provider.publicKey,
          pythStorage: PYTH_STORAGE,
          instructionsSysvar: web3.SYSVAR_INSTRUCTIONS_PUBKEY,
        })
        .remainingAccounts([{ pubkey: pythSolFeed, isSigner: false, isWritable: true }])
        .instruction()
    );
    await sendAndConfirmExpectError(txExpired, "untrustedSigner");

    // 3. Future timestamp beyond +60s drift guard
    const futureMsg = signPythMessage(
      encodePythPayload((BigInt(Date.now()) + 120_000n) * 1_000n, 2, [{ feedId: 6, price: 99_999n }]),
      PYTH_ACTIVE_PRIV
    );
    const txFuture = new web3.Transaction().add(
      buildEd25519Ix(futureMsg, 1),
      await program.methods
        .updatePythFeeds({ message: futureMsg, targets: [{ feedId: 6, bump: pythSolBump }], ed25519InstructionIndex: 0 })
        .accounts({
          payer: provider.publicKey,
          pythStorage: PYTH_STORAGE,
          instructionsSysvar: web3.SYSVAR_INSTRUCTIONS_PUBKEY,
        })
        .remainingAccounts([{ pubkey: pythSolFeed, isSigner: false, isWritable: true }])
        .instruction()
    );
    await sendAndConfirmExpectError(txFuture, "timestampInFuture");

    // 4. Atomic batch rollback: valid first row + invalid bump on second row leaves BOTH feeds untouched
    const sorted = [
      { pubkey: pythSolFeed, feedId: 6, bump: pythSolBump },
      { pubkey: pythBtcFeed, feedId: 1, bump: pythBtcBump },
    ].sort((a, b) => Buffer.compare(a.pubkey.toBuffer(), b.pubkey.toBuffer()));
    const validBatchMsg = signPythMessage(
      encodePythPayload(nowUs + 900_000n, 2, [
        { feedId: 6, price: 19_000_000_000n },
        { feedId: 1, price: 9_700_000_000_000n },
      ]),
      PYTH_ACTIVE_PRIV
    );
    const txRollback = new web3.Transaction().add(
      buildEd25519Ix(validBatchMsg, 1),
      await program.methods
        .updatePythFeeds({
          message: validBatchMsg,
          targets: [
            { feedId: sorted[0].feedId, bump: sorted[0].bump },
            { feedId: sorted[1].feedId, bump: (sorted[1].bump + 1) & 0xff },
          ],
          ed25519InstructionIndex: 0,
        })
        .accounts({
          payer: provider.publicKey,
          pythStorage: PYTH_STORAGE,
          instructionsSysvar: web3.SYSVAR_INSTRUCTIONS_PUBKEY,
        })
        .remainingAccounts(sorted.map(({ pubkey }) => ({ pubkey, isSigner: false, isWritable: true })))
        .instruction()
    );
    await sendAndConfirmExpectError(txRollback, "invalidBatch");

    assert.deepEqual((await provider.connection.getAccountInfo(pythSolFeed, "confirmed"))!.data, solBefore);
    assert.deepEqual((await provider.connection.getAccountInfo(pythBtcFeed, "confirmed"))!.data, btcBefore);

    // 5. Stork signature forged by wrong EVM key must fail
    const badStork = signStorkUpdate(
      "SOLUSD",
      storkSolBump,
      BigInt(Date.now()) * 1_000_000n + 500_000_000n,
      999_000_000_000_000_000_000n,
      new Uint8Array(32).fill(7)
    );
    const txBadStork = await program.methods
      .updateStorkFeeds([badStork])
      .accounts({ payer: provider.publicKey, storkConfig: STORK_CONFIG })
      .remainingAccounts([{ pubkey: storkSolFeed, isSigner: false, isWritable: true }])
      .transaction();
    await sendAndConfirmExpectError(txBadStork, "invalidSignature");
  });

  it("delegates price feeds on base layer", async () => {
    await program.methods
      .delegatePriceFeed("stork-oracle", "SOLUSD")
      .accounts({ payer: provider.publicKey })
      .rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });

    await program.methods
      .delegatePriceFeed("pyth-lazer", "6")
      .accounts({ payer: provider.publicKey })
      .rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });

    await program.methods
      .delegatePriceFeed("pyth-lazer", "2")
      .accounts({ payer: provider.publicKey })
      .rpc({ preflightCommitment: "confirmed", commitment: "confirmed" });

    const dlpId = new web3.PublicKey("DELeGGvXpWV2fqJUhqcF5ZSYMS4JTLjteaAMARRSaeSh");
    for (const feed of [storkSolFeed, pythSolFeed, pythEthFeed]) {
      const [record] = web3.PublicKey.findProgramAddressSync(
        [Buffer.from("delegation"), feed.toBuffer()],
        dlpId
      );
      const recordInfo = await provider.connection.getAccountInfo(record, "confirmed");
      assert.ok(recordInfo);
      assert.deepEqual(
        recordInfo.data.subarray(8, 40),
        web3.SystemProgram.programId.toBuffer(),
        "feed must be delegated as a confined account"
      );
    }
  });

  it("reads and updates 144B and legacy 134B confined feeds (Pyth + Stork verified) on ER when PROVIDER_ENDPOINT is set", async function () {
    if (!process.env.PROVIDER_ENDPOINT) this.skip();
    const erProvider = new anchor.AnchorProvider(
      new anchor.web3.Connection(process.env.PROVIDER_ENDPOINT, {
        wsEndpoint: process.env.WS_ENDPOINT,
      }),
      anchor.Wallet.local()
    );
    const erProgram = new Program(program.idl, erProvider);

    // 1. Verified Pyth Ed25519 batch on ER updating both a resized 144B feed (SOL) and an
    //    un-resized 134B confined legacy feed (ETH) in the same atomic transaction.
    const ethBefore = await erProvider.connection.getAccountInfo(pythEthFeed, "confirmed");
    assert.ok(ethBefore);
    assert.equal(ethBefore.data.length, 134);

    const baseSec = BigInt(Math.floor(Date.now() / 1000));
    const t1Ms = baseSec * 1_000n + 200n;
    const msg1 = signPythMessage(
      encodePythPayload(t1Ms * 1_000n, 2, [
        { feedId: 6, price: 18_750_000_000n },
        { feedId: 2, price: 320_000_000_000n },
      ]),
      PYTH_ACTIVE_PRIV
    );
    const sorted = [
      { pubkey: pythSolFeed, feedId: 6, bump: pythSolBump },
      { pubkey: pythEthFeed, feedId: 2, bump: pythEthBump },
    ].sort((a, b) => Buffer.compare(a.pubkey.toBuffer(), b.pubkey.toBuffer()));
    const edIx1 = buildEd25519Ix(msg1, 1);
    const updateIx1 = await erProgram.methods
      .updatePythFeeds({
        message: msg1,
        targets: sorted.map(({ feedId, bump }) => ({ feedId, bump })),
        ed25519InstructionIndex: 0,
      })
      .accounts({
        payer: erProvider.publicKey,
        pythStorage: PYTH_STORAGE,
        instructionsSysvar: web3.SYSVAR_INSTRUCTIONS_PUBKEY,
      })
      .remainingAccounts(sorted.map(({ pubkey }) => ({ pubkey, isSigner: false, isWritable: true })))
      .instruction();

    await erProvider.sendAndConfirm(new web3.Transaction().add(edIx1, updateIx1), [], {
      skipPreflight: true,
      commitment: "confirmed",
    });

    const info = await erProvider.connection.getAccountInfo(pythSolFeed, "confirmed");
    assert.ok(info && info.data.length === 144);
    assert.equal(info.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), t1Ms);
    const decoded = erProgram.coder.accounts.decode("priceUpdateV3", info.data);
    assert.equal(decoded.priceMessage.price.toString(), "18750000000");

    const ethAfter = await erProvider.connection.getAccountInfo(pythEthFeed, "confirmed");
    assert.ok(ethAfter && ethAfter.data.length === 134);
    const decodedEth = erProgram.coder.accounts.decode("priceUpdateV3", ethAfter.data);
    assert.equal(decodedEth.priceMessage.price.toString(), "320000000000");

    // 2. Same-second sub-second Pyth update (+250ms within same whole second) advances SOL ms timestamp.
    const t2Ms = baseSec * 1_000n + 450n;
    const msg2 = signPythMessage(
      encodePythPayload(t2Ms * 1_000n, 2, [{ feedId: 6, price: 18_810_000_000n }]),
      PYTH_ACTIVE_PRIV
    );
    const edIx2 = buildEd25519Ix(msg2, 1);
    const updateIx2 = await erProgram.methods
      .updatePythFeeds({ message: msg2, targets: [{ feedId: 6, bump: pythSolBump }], ed25519InstructionIndex: 0 })
      .accounts({
        payer: erProvider.publicKey,
        pythStorage: PYTH_STORAGE,
        instructionsSysvar: web3.SYSVAR_INSTRUCTIONS_PUBKEY,
      })
      .remainingAccounts([{ pubkey: pythSolFeed, isSigner: false, isWritable: true }])
      .instruction();
    await erProvider.sendAndConfirm(new web3.Transaction().add(edIx2, updateIx2), [], {
      skipPreflight: true,
      commitment: "confirmed",
    });

    const solT2 = await erProvider.connection.getAccountInfo(pythSolFeed, "confirmed");
    assert.ok(solT2);
    assert.equal(solT2.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), t2Ms);
    assert.equal(
      erProgram.coder.accounts.decode("priceUpdateV3", solT2.data).priceMessage.price.toString(),
      "18810000000"
    );

    // 3. Verified Stork secp256k1 update on ER (reading cloned L1 StorkConfig).
    const storkMs = t2Ms + 50n;
    const storkUpdate = signStorkUpdate(
      "SOLUSD",
      storkSolBump,
      storkMs * 1_000_000n,
      187_600_000_000_000_000_000n
    );
    const storkTx = await erProgram.methods
      .updateStorkFeeds([storkUpdate])
      .accounts({
        payer: erProvider.publicKey,
        storkConfig: STORK_CONFIG,
      })
      .remainingAccounts([{ pubkey: storkSolFeed, isSigner: false, isWritable: true }])
      .transaction();
    await erProvider.sendAndConfirm(storkTx, [], { skipPreflight: true, commitment: "confirmed" });

    const storkInfo = await erProvider.connection.getAccountInfo(storkSolFeed, "confirmed");
    assert.ok(storkInfo && storkInfo.data.length === 144);
    assert.equal(storkInfo.data.readBigInt64LE(PUBLISH_TIME_MS_OFFSET), storkMs);
    assert.equal(
      erProgram.coder.accounts.decode("priceUpdateV3", storkInfo.data).priceMessage.price.toString(),
      "187600000000000"
    );

    // 4. Consumer `sample()` (`PriceUpdateV2::try_deserialize_unchecked`) works on ER for both
    //    144B resized and 134B legacy confined feeds.
    for (const feed of [pythSolFeed, pythEthFeed]) {
      const sampleTx = await erProgram.methods
        .sample()
        .accounts({ priceUpdate: feed })
        .transaction();
      await erProvider.sendAndConfirm(sampleTx, [], { skipPreflight: true, commitment: "confirmed" });
    }
  });
});
