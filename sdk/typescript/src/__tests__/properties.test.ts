/**
 * Property tests: each statement below is checked over many generated
 * inputs, next to the single-case regression tests in the other files.
 */
import { describe, it, expect, afterEach } from 'vitest';
import fc from 'fast-check';
import type { PublicClient, WalletClient, Transport, Chain } from 'viem';
import { serializeF64List } from '../hash';
import { ApiError, NetworkError, ServiceHealthError } from '../errors';
import { Client } from '../client';
import { checkHealth, checkReady } from '../health';
import {
  LightGBMConverter,
  ModelParseError,
  InputValidationError,
  sha256BitLengthWords,
} from '../lightgbm';
import { ProverRegistryClient } from '../prover-registry';
import { DAGBatchVerifier } from '../batch-verifier';

type Hex = `0x${string}`;

const originalFetch = globalThis.fetch;
afterEach(() => {
  globalThis.fetch = originalFetch;
});

function jsonResponse(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

// ---------------------------------------------------------------------------
// serializeF64List lays numbers out as serde_json does
// ---------------------------------------------------------------------------

describe('serializeF64List (property)', () => {
  it('reads back as the same number, keeps the sign of zero, and uses serde_json layout', () => {
    fc.assert(
      fc.property(fc.double({ noNaN: true, noDefaultInfinity: true }), (v) => {
        const s = new TextDecoder().decode(serializeF64List([v])).slice(1, -1);
        // Round trip, including -0.
        expect(Object.is(JSON.parse(s), v)).toBe(true);
        const abs = Math.abs(v);
        const scientific = abs !== 0 && (abs < 1e-5 || abs >= 1e16);
        if (scientific) {
          // Exponent with an explicit sign: 1e+16, 2.5e-6.
          expect(s).toMatch(/^-?\d(\.\d+)?e[+-]\d+$/);
        } else {
          // Plain decimal with a fraction part: 1.0, 0.00001.
          expect(s).toMatch(/^-?\d+\.\d+$/);
        }
      }),
    );
  });

  it('refuses NaN and Infinity anywhere in the list', () => {
    fc.assert(
      fc.property(
        fc.array(fc.double({ noNaN: true, noDefaultInfinity: true }), { maxLength: 5 }),
        fc.constantFrom(NaN, Infinity, -Infinity),
        fc.nat(),
        (finite, bad, pos) => {
          const values = [...finite];
          values.splice(pos % (values.length + 1), 0, bad);
          expect(() => serializeF64List(values)).toThrow(RangeError);
        },
      ),
    );
  });
});

// ---------------------------------------------------------------------------
// ApiError: classification of bodies without a code, retry delay cap
// ---------------------------------------------------------------------------

const MAX_RETRY_DELAY_MS = 60_000;

describe('ApiError.fromResponse (property)', () => {
  it('caps any server retry hint at 60 s', () => {
    fc.assert(
      fc.property(
        fc.oneof(
          fc.double({ min: 0, max: 1e12, noNaN: true }).map((s) => ({ retry_after_seconds: s })),
          fc
            .double({ min: 1, max: 1e15, noNaN: true })
            .map((ms) => ({ retry: { retryable: true, retryAfterMs: ms } })),
        ),
        fc.constantFrom(429, 503, 502, 504),
        (body, status) => {
          const delay = ApiError.fromResponse(body, status).retryDelayMs;
          expect(delay).toBeDefined();
          expect(delay!).toBeLessThanOrEqual(MAX_RETRY_DELAY_MS);
        },
      ),
    );
  });

  // A body without a string `code`: proxy pages, {"error": ...} bodies, null.
  const codelessBody = fc.oneof(
    fc.constant(null),
    fc.constant(undefined),
    fc.record(
      {
        error: fc.oneof(fc.string(), fc.integer(), fc.constant(null)),
        message: fc.oneof(fc.string(), fc.integer()),
        code: fc.oneof(fc.integer(), fc.constant(null), fc.boolean()),
      },
      { requiredKeys: [] },
    ),
  );

  it('classifies a codeless body by its HTTP status', () => {
    fc.assert(
      fc.property(codelessBody, fc.integer({ min: 400, max: 599 }), (body, status) => {
        // eslint-disable-next-line @typescript-eslint/no-explicit-any
        const err = ApiError.fromResponse(body as any, status);
        expect(err.httpStatus).toBe(status);
        expect(typeof err.code).toBe('string');
        expect(err.isRetryable).toBe([429, 502, 503, 504].includes(status));
      }),
    );
  });
});

// ---------------------------------------------------------------------------
// Client.request: a write is retried only after 429 or 503
// ---------------------------------------------------------------------------

describe('Client.request retries (property)', () => {
  const writeMethod = fc.constantFrom('POST', 'DELETE', 'PUT', 'PATCH', 'post');

  it('sends a write once after a failure that does not say the server refused it', async () => {
    await fc.assert(
      fc.asyncProperty(
        writeMethod,
        fc.oneof(fc.constantFrom(500, 502, 504), fc.constant('network' as const)),
        fc.integer({ min: 2, max: 4 }),
        async (method, failure, maxRetries) => {
          let calls = 0;
          globalThis.fetch = async () => {
            calls++;
            if (failure === 'network') {
              throw new TypeError('fetch failed');
            }
            return jsonResponse(failure, { error: 'upstream', retry_after_seconds: 0.001 });
          };
          const client = new Client({ baseUrl: 'http://localhost:1', maxRetries });
          const err = await client.request(method, '/requests', { body: {} }).catch((e: unknown) => e);
          expect(err).toBeInstanceOf(ApiError);
          expect(calls).toBe(1);
        },
      ),
      { numRuns: 60 },
    );
  });

  it('retries a write after 429 or 503 up to maxRetries', async () => {
    await fc.assert(
      fc.asyncProperty(
        writeMethod,
        fc.constantFrom(429, 503),
        fc.integer({ min: 1, max: 4 }),
        async (method, status, maxRetries) => {
          let calls = 0;
          globalThis.fetch = async () => {
            calls++;
            return jsonResponse(status, { error: 'busy', retry_after_seconds: 0.001 });
          };
          const client = new Client({ baseUrl: 'http://localhost:1', maxRetries });
          await client.request(method, '/requests', { body: {} }).catch(() => undefined);
          expect(calls).toBe(maxRetries);
        },
      ),
      { numRuns: 40 },
    );
  });
});

// ---------------------------------------------------------------------------
// checkHealth / checkReady read only 200 and 503, and 503 is never healthy
// ---------------------------------------------------------------------------

describe('indexer health checks (property)', () => {
  const anyBody = fc.oneof(
    fc.record({ status: fc.constantFrom('ok', 'degraded'), ready: fc.boolean() }),
    fc.jsonValue(),
  );
  const otherStatus = fc
    .integer({ min: 200, max: 599 })
    .filter((s) => s !== 200 && s !== 503 && s !== 204 && s !== 205 && s !== 304);

  it('any status but 200 or 503 is a NetworkError carrying that status', async () => {
    await fc.assert(
      fc.asyncProperty(otherStatus, anyBody, async (status, body) => {
        globalThis.fetch = async () => jsonResponse(status, body);
        const h = await checkHealth('http://localhost:1').catch((e: unknown) => e);
        expect(h).toBeInstanceOf(NetworkError);
        expect((h as NetworkError).httpStatus).toBe(status);
        const r = await checkReady('http://localhost:1').catch((e: unknown) => e);
        expect(r).toBeInstanceOf(NetworkError);
        expect((r as NetworkError).httpStatus).toBe(status);
      }),
      { numRuns: 100 },
    );
  });

  it('a 503 is never healthy or ready, whatever its body says', async () => {
    await fc.assert(
      fc.asyncProperty(
        fc.record({ status: fc.constantFrom('ok', 'degraded'), ready: fc.boolean() }),
        async (body) => {
          globalThis.fetch = async () => jsonResponse(503, body);
          const h = await checkHealth('http://localhost:1').catch((e: unknown) => e);
          expect(h).toBeInstanceOf(ServiceHealthError);
          const r = await checkReady('http://localhost:1');
          expect(r.ready).toBe(false);
        },
      ),
      { numRuns: 50 },
    );
  });
});

// ---------------------------------------------------------------------------
// LightGBM converter input validation
// ---------------------------------------------------------------------------

function model(
  split: Record<string, unknown>,
  leaf: Record<string, unknown>,
  top: Record<string, unknown>,
): string {
  return JSON.stringify({
    num_class: 1,
    max_feature_idx: 1,
    ...top,
    tree_info: [
      {
        tree_structure: {
          split_index: 0,
          split_feature: 0,
          threshold: 1.0,
          decision_type: '<=',
          left_child: { leaf_index: 0, leaf_value: 0.1, ...leaf },
          right_child: { leaf_index: 1, leaf_value: 0.2 },
          ...split,
        },
      },
    ],
  });
}

describe('LightGBMConverter (property)', () => {
  // Values that are not a finite JSON number. NaN and Infinity reach the
  // parser as null after JSON.stringify, as they would from a real file.
  const notANumber = fc.oneof(
    fc.constant(undefined),
    fc.constant(null),
    fc.boolean(),
    fc.string(),
    fc.double().map((d) => String(d)),
    fc.integer().map((i) => String(i)),
    fc.array(fc.integer(), { maxLength: 2 }),
    fc.constant(NaN),
    fc.constant(Infinity),
  );
  const notAnInteger = fc.oneof(
    notANumber,
    fc.double({ noNaN: true, noDefaultInfinity: true }).filter((d) => !Number.isInteger(d)),
  );

  // threshold and leaf_value may be any finite number (integer or not);
  // split_feature and max_feature_idx must also be integers.
  it('rejects a non-number or non-finite threshold or leaf_value, and a non-integer split_feature or max_feature_idx', () => {
    fc.assert(
      fc.property(
        fc.oneof(
          notANumber.map((v) => model({ threshold: v }, {}, {})),
          notAnInteger.map((v) => model({ split_feature: v }, {}, {})),
          notANumber.map((v) => model({}, { leaf_value: v }, {})),
          notAnInteger
            .filter((v) => v !== undefined)
            .map((v) => model({}, {}, { max_feature_idx: v })),
        ),
        (json) => {
          expect(() => LightGBMConverter.fromJSON(json)).toThrow(ModelParseError);
        },
      ),
    );
  });

  it('accepts any finite threshold and leaf_value, integer or not', () => {
    const finite = fc.double({ noNaN: true, noDefaultInfinity: true });
    fc.assert(
      fc.property(finite, finite, (threshold, leafValue) => {
        expect(() => LightGBMConverter.fromJSON(model({ threshold }, { leaf_value: leafValue }, {}))).not.toThrow();
      }),
    );
  });

  const HEX = '0123456789abcdefABCDEF';
  const hexChar = fc.constantFrom(...HEX.split(''));
  const nonHexChar = fc.constantFrom(...'ghxzGXZ -+_.:/!#%'.split(''));

  it('rejects any sample id with a non-hex character', () => {
    const json = model({}, {}, {});
    fc.assert(
      fc.property(
        fc.array(hexChar, { minLength: 0, maxLength: 63 }),
        nonHexChar,
        fc.nat(),
        (chars, bad, pos) => {
          const all = [...chars];
          all.splice(pos % (all.length + 1), 0, bad);
          const id = ('0x' + all.join('')) as Hex;
          const conv = LightGBMConverter.fromJSON(json);
          expect(() => conv.addSample(id, [1.0, 2.0])).toThrow(InputValidationError);
        },
      ),
    );
  });

  it('sha256 length words always encode byteLen * 8 exactly', () => {
    fc.assert(
      fc.property(fc.integer({ min: 0, max: 2 ** 50 }), (byteLen) => {
        const [hi, lo] = sha256BitLengthWords(byteLen);
        expect(hi).toBeGreaterThanOrEqual(0);
        expect(hi).toBeLessThan(2 ** 32);
        expect(lo).toBeGreaterThanOrEqual(0);
        expect(lo).toBeLessThan(2 ** 32);
        expect(BigInt(hi) * 2n ** 32n + BigInt(lo)).toBe(BigInt(byteLen) * 8n);
      }),
    );
  });
});

// ---------------------------------------------------------------------------
// Contract writes fail on a mined but reverted transaction
// ---------------------------------------------------------------------------

describe('ProverRegistryClient writes (property)', () => {
  const write = fc.constantFrom<
    [string, (c: ProverRegistryClient) => Promise<Hex>]
  >(
    ['register', (c) => c.registerProver(10n, 'x')],
    ['deactivate', (c) => c.deregisterProver()],
    ['reactivate', (c) => c.reactivateProver()],
    ['addStake', (c) => c.addStake(1n)],
    ['withdrawStake', (c) => c.withdrawStake(1n)],
    ['slash', (c) => c.slash('0x1234567890abcdef1234567890abcdef12345678', 'r')],
    ['recordSuccess', (c) => c.recordSuccess('0x1234567890abcdef1234567890abcdef12345678', 1n)],
  );
  const txHash = fc
    .uint8Array({ minLength: 32, maxLength: 32 })
    .map((b) => ('0x' + Buffer.from(b).toString('hex')) as Hex);

  it('a write resolves only when the receipt says success', async () => {
    await fc.assert(
      fc.asyncProperty(
        write,
        txHash,
        fc.constantFrom('success', 'reverted'),
        fc.bigInt({ min: 0n, max: 2n ** 64n }),
        async ([name, call], hash, status, blockNumber) => {
          const client = new ProverRegistryClient(
            // eslint-disable-next-line @typescript-eslint/no-explicit-any
            { waitForTransactionReceipt: async () => ({ status, blockNumber }) } as any,
            // eslint-disable-next-line @typescript-eslint/no-explicit-any
            { writeContract: async () => hash } as any,
            '0x1234567890abcdef1234567890abcdef12345678',
          );
          const out = await call(client).catch((e: unknown) => e);
          if (status === 'success') {
            expect(out).toBe(hash);
          } else {
            expect(out).toBeInstanceOf(ApiError);
            expect((out as ApiError).code).toBe('WZK-4002');
            expect((out as ApiError).details).toMatchObject({ transactionHash: hash, functionName: name });
          }
        },
      ),
    );
  });
});

// ---------------------------------------------------------------------------
// DAGBatchVerifier: arguments sent, and session id from the right event
// ---------------------------------------------------------------------------

describe('DAGBatchVerifier.startVerification (property)', () => {
  const CONTRACT: Hex = '0x1111111111111111111111111111111111111111';
  const CONTRACT_UPPER: Hex = '0x1111111111111111111111111111111111111111'.toUpperCase().replace('0X', '0x') as Hex;
  const OTHER: Hex = '0x2222222222222222222222222222222222222222';
  // keccak256 of the event signatures in RemainderVerifier.sol, written out
  // (computed with `cast keccak`), not derived the way the SDK derives them.
  const STARTED: Hex = '0x22fb3fc90374af115b802a6b30d90b401d61b394debbd2e04f297f5bf94bf83b';
  const FINALIZED: Hex = '0xf1a6e0eeb4c44528fa846a2402f19a52842b2dbef227d8fbd7c7f9609845fe92';

  type Log = { address: Hex; topics: Hex[]; data: Hex };

  function verifierWith(logs: Log[]) {
    let sentArgs: unknown[] | undefined;
    const publicClient = {
      waitForTransactionReceipt: async () => ({ status: 'success', gasUsed: 1n, blockNumber: 1n, logs }),
    } as unknown as PublicClient<Transport, Chain>;
    const walletClient = {
      writeContract: async (req: { args: unknown[] }) => {
        sentArgs = req.args;
        return `0x${'12'.repeat(32)}`;
      },
    } as unknown as WalletClient<Transport, Chain>;
    return { v: new DAGBatchVerifier(publicClient, walletClient, CONTRACT), sent: () => sentArgs };
  }

  const ID = (n: number) => ('0x' + n.toString(16).padStart(64, '0')) as Hex;
  const started = (address: Hex, id: Hex): Log => ({ address, topics: [STARTED, id, ID(0xc1)], data: '0x' });

  it('known answers: the session id is topics[1] of the first DAGBatchSessionStarted log of the contract', async () => {
    const cases: { logs: Log[]; want: Hex | null }[] = [
      { logs: [], want: null },
      { logs: [started(CONTRACT, ID(1))], want: ID(1) },
      { logs: [started(CONTRACT_UPPER, ID(2))], want: ID(2) },
      { logs: [started(OTHER, ID(3))], want: null },
      { logs: [started(OTHER, ID(3)), started(CONTRACT, ID(4))], want: ID(4) },
      { logs: [started(CONTRACT, ID(5)), started(CONTRACT, ID(6))], want: ID(5) },
      { logs: [{ address: CONTRACT, topics: [FINALIZED, ID(7), ID(0xc1)], data: '0x' }], want: null },
      { logs: [{ address: CONTRACT, topics: [STARTED, ID(8)], data: '0x' }], want: null },
      { logs: [{ address: CONTRACT, topics: [STARTED, ID(9), ID(0xc1), ID(10)], data: '0x' }], want: null },
      {
        logs: [{ address: CONTRACT, topics: [STARTED.toUpperCase().replace('0X', '0x') as Hex, ID(11), ID(0xc1)], data: '0x' }],
        want: ID(11),
      },
      {
        logs: [
          { address: CONTRACT, topics: [FINALIZED, ID(12), ID(0xc1)], data: '0x' },
          { address: CONTRACT, topics: [STARTED, ID(13)], data: '0x' },
          started(OTHER, ID(14)),
          started(CONTRACT, ID(15)),
        ],
        want: ID(15),
      },
    ];
    for (const [i, { logs, want }] of cases.entries()) {
      const { v } = verifierWith(logs);
      const out = await v.startVerification(ID(0xaa), '0x01', '0x02', '0x03').catch((e: unknown) => e);
      if (want) {
        expect(out, `case ${i}`).toMatchObject({ sessionId: want });
      } else {
        expect(out, `case ${i}`).toBeInstanceOf(Error);
        expect((out as Error).message, `case ${i}`).toMatch('DAGBatchSessionStarted event not found');
      }
    }
  });

  const word = fc
    .uint8Array({ minLength: 32, maxLength: 32 })
    .map((b) => ('0x' + Buffer.from(b).toString('hex')) as Hex);
  const bytes = fc
    .uint8Array({ maxLength: 40 })
    .map((b) => ('0x' + Buffer.from(b).toString('hex')) as Hex);
  // Logs that are not a SessionStarted log of the contract, by construction:
  // another address, another first topic, or a topic count other than 3.
  const decoy: fc.Arbitrary<Log> = fc.oneof(
    fc.tuple(word, word).map(([a, b]) => ({ address: OTHER, topics: [STARTED, a, b], data: '0x' as Hex })),
    fc
      .tuple(fc.oneof(fc.constant(FINALIZED), word.filter((w) => w.toLowerCase() !== STARTED)), fc.array(word, { maxLength: 3 }))
      .map(([t0, rest]) => ({ address: CONTRACT, topics: [t0, ...rest], data: '0x' as Hex })),
    fc
      .oneof(fc.array(word, { maxLength: 1 }), fc.array(word, { minLength: 3, maxLength: 4 }))
      .map((rest) => ({ address: CONTRACT, topics: [STARTED, ...rest], data: '0x' as Hex })),
  );
  const genuine = fc
    .tuple(fc.constantFrom(CONTRACT, CONTRACT_UPPER), word, word)
    .map(([address, id, c]) => ({ address, topics: [STARTED, id, c], data: '0x' as Hex }));

  it('sends the given arguments and returns the planted first SessionStarted log of the contract among decoys', async () => {
    await fc.assert(
      fc.asyncProperty(
        fc.array(decoy, { maxLength: 4 }),
        fc.option(genuine),
        fc.array(fc.oneof(decoy, genuine), { maxLength: 3 }),
        word,
        bytes,
        bytes,
        bytes,
        async (before, planted, after, circuitHash, proof, publicInputs, gensData) => {
          const logs = planted ? [...before, planted, ...after] : before;
          const { v, sent } = verifierWith(logs);
          const out = await v
            .startVerification(circuitHash, proof, publicInputs, gensData)
            .catch((e: unknown) => e);
          expect(sent()).toEqual([proof, circuitHash, publicInputs, gensData]);
          if (planted) {
            expect(out).toMatchObject({ sessionId: planted.topics[1] });
          } else {
            expect(out).toBeInstanceOf(Error);
            expect((out as Error).message).toMatch('DAGBatchSessionStarted event not found');
          }
        },
      ),
    );
  });
});
