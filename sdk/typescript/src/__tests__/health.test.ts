/**
 * Tests for the standalone checkHealth() and checkReady() functions.
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { checkHealth, checkReady } from '../health';
import type { IndexerHealthResponse, IndexerReadyResponse } from '../health';
import { ServiceHealthError, TimeoutError, NetworkError } from '../errors';

const originalFetch = globalThis.fetch;

function mockFetch(impl: typeof fetch) {
  globalThis.fetch = impl;
}

function restoreFetch() {
  globalThis.fetch = originalFetch;
}

/**
 * A fetch that sends 200 headers and the start of a JSON body, then stalls.
 * Like a real fetch, the body stream fails with AbortError once the
 * request's signal aborts.
 */
function stallingBodyFetch(): typeof fetch {
  return async (_input: RequestInfo | URL, init?: RequestInit) => {
    const body = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode('{"status":'));
        init?.signal?.addEventListener('abort', () => {
          controller.error(new DOMException('The operation was aborted.', 'AbortError'));
        });
      },
    });
    return new Response(body, {
      status: 200,
      headers: { 'Content-Type': 'application/json' },
    });
  };
}

function jsonResponse(body: unknown, status: number): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

describe('checkHealth', () => {
  afterEach(() => {
    restoreFetch();
    vi.useRealTimers();
  });

  it('returns a typed health response when the indexer is healthy', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          status: 'ok',
          last_indexed_block: 54321,
          total_results: 100,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    const health = await checkHealth('http://localhost:8081');

    expect(health.status).toBe('ok');
    expect(health.lastIndexedBlock).toBe(54321);
    expect(health.totalResults).toBe(100);
  });

  it('includes version and uptime when provided by indexer', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          status: 'ok',
          last_indexed_block: 100,
          total_results: 10,
          version: '1.2.3',
          uptime_seconds: 3600,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    const health = await checkHealth('http://localhost:8081');

    expect(health.status).toBe('ok');
    expect(health.version).toBe('1.2.3');
    expect(health.uptimeSeconds).toBe(3600);
  });

  it('throws ServiceHealthError when status is degraded', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          status: 'degraded',
          last_indexed_block: 50,
          total_results: 3,
        }),
        { status: 503, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    await expect(checkHealth('http://localhost:8081')).rejects.toThrow(
      ServiceHealthError,
    );

    try {
      await checkHealth('http://localhost:8081');
    } catch (e) {
      expect(e).toBeInstanceOf(ServiceHealthError);
      const err = e as ServiceHealthError;
      expect(err.status).toBe('degraded');
      expect(err.lastIndexedBlock).toBe(50);
      expect(err.totalResults).toBe(3);
    }
  });

  it('throws ServiceHealthError for any non-ok status', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          status: 'error',
          last_indexed_block: 0,
          total_results: 0,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    await expect(checkHealth('http://localhost:8081')).rejects.toThrow(
      ServiceHealthError,
    );
  });

  it('throws NetworkError when fetch fails (connection refused)', async () => {
    mockFetch(async () => {
      throw new Error('Connection refused');
    });

    await expect(checkHealth('http://localhost:8081')).rejects.toThrow(
      NetworkError,
    );

    try {
      await checkHealth('http://localhost:8081');
    } catch (e) {
      expect(e).toBeInstanceOf(NetworkError);
      expect((e as NetworkError).message).toContain('Connection refused');
    }
  });

  it('throws TimeoutError when request exceeds timeout', async () => {
    mockFetch(async (_input: RequestInfo | URL, init?: RequestInit) => {
      return new Promise<Response>((_resolve, reject) => {
        if (init?.signal) {
          init.signal.addEventListener('abort', () => {
            reject(
              new DOMException('The operation was aborted.', 'AbortError'),
            );
          });
        }
      });
    });

    await expect(
      checkHealth('http://localhost:8081', { timeout: 50 }),
    ).rejects.toThrow(TimeoutError);
  });

  it('defaults to 5000ms timeout', async () => {
    vi.useFakeTimers();
    mockFetch(async (_input: RequestInfo | URL, init?: RequestInit) => {
      return new Promise<Response>((_resolve, reject) => {
        if (init?.signal) {
          init.signal.addEventListener('abort', () => {
            reject(
              new DOMException('The operation was aborted.', 'AbortError'),
            );
          });
        }
      });
    });

    // No timeout option, so the default applies.
    let settled = false;
    const outcome = checkHealth('http://localhost:8081').then(
      () => 'resolved',
      (e: unknown) => e,
    ).finally(() => {
      settled = true;
    });

    await vi.advanceTimersByTimeAsync(4999);
    expect(settled).toBe(false);
    await vi.advanceTimersByTimeAsync(1);
    expect(settled).toBe(true);

    const err = await outcome;
    expect(err).toBeInstanceOf(TimeoutError);
    expect((err as TimeoutError).timeoutMs).toBe(5000);
  });

  it('strips trailing slash from indexer URL', async () => {
    let requestedUrl = '';
    mockFetch(async (input: RequestInfo | URL) => {
      requestedUrl = typeof input === 'string' ? input : input.toString();
      return new Response(
        JSON.stringify({
          status: 'ok',
          last_indexed_block: 1,
          total_results: 0,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      );
    });

    await checkHealth('http://localhost:8081/');

    expect(requestedUrl).toBe('http://localhost:8081/health');
  });

  it('constructs the correct URL path', async () => {
    let requestedUrl = '';
    mockFetch(async (input: RequestInfo | URL) => {
      requestedUrl = typeof input === 'string' ? input : input.toString();
      return new Response(
        JSON.stringify({
          status: 'ok',
          last_indexed_block: 1,
          total_results: 0,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      );
    });

    await checkHealth('http://my-indexer:9090');

    expect(requestedUrl).toBe('http://my-indexer:9090/health');
  });

  it('handles missing fields gracefully with defaults', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({ status: 'ok' }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    const health = await checkHealth('http://localhost:8081');

    expect(health.status).toBe('ok');
    expect(health.lastIndexedBlock).toBe(0);
    expect(health.totalResults).toBe(0);
    expect(health.version).toBeUndefined();
    expect(health.uptimeSeconds).toBeUndefined();
  });

  it('treats unknown status as unhealthy', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          last_indexed_block: 10,
          total_results: 5,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    // Missing status field defaults to 'unknown', which is not 'ok'
    await expect(checkHealth('http://localhost:8081')).rejects.toThrow(
      ServiceHealthError,
    );
  });

  it('times out when the body stalls after the headers arrive', async () => {
    mockFetch(stallingBodyFetch());
    await expect(
      checkHealth('http://localhost:8081', { timeout: 50 }),
    ).rejects.toThrow(TimeoutError);
  }, 2000);

  it('reports a rate-limited answer as a failed check with its HTTP status', async () => {
    mockFetch(async () => jsonResponse({ error: 'rate limit exceeded' }, 429));
    const err = await checkHealth('http://localhost:8081').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(NetworkError);
    expect(err).not.toBeInstanceOf(ServiceHealthError);
    expect((err as NetworkError).httpStatus).toBe(429);
  });

  it('reports a 503 without a JSON body as a failed check with its HTTP status', async () => {
    mockFetch(async () => new Response('<html>Service Unavailable</html>', { status: 503 }));
    const err = await checkHealth('http://localhost:8081').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(NetworkError);
    expect((err as NetworkError).httpStatus).toBe(503);
  });

  it('treats a 503 as unhealthy even when the body says ok', async () => {
    mockFetch(async () =>
      jsonResponse({ status: 'ok', last_indexed_block: 5, total_results: 1 }, 503),
    );
    await expect(checkHealth('http://localhost:8081')).rejects.toThrow(
      ServiceHealthError,
    );
  });

  it('exports IndexerHealthResponse type correctly', () => {
    // Compile-time type check -- if this compiles, the type is correct
    const _mock: IndexerHealthResponse = {
      status: 'ok',
      lastIndexedBlock: 0,
      totalResults: 0,
      version: '1.0.0',
      uptimeSeconds: 42,
    };
    expect(_mock.status).toBe('ok');
  });
});

describe('checkReady', () => {
  afterEach(() => {
    restoreFetch();
  });

  it('returns a typed ready response when all checks pass', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          ready: true,
          checks: { db: 'ok', indexing: 'ok' },
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    const ready = await checkReady('http://localhost:8081');

    expect(ready.ready).toBe(true);
    expect(ready.checks.db).toBe('ok');
    expect(ready.checks.indexing).toBe('ok');
  });

  it('returns ready=false without throwing when a check fails', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          ready: false,
          checks: { db: 'connection refused', indexing: 'ok' },
        }),
        { status: 503, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    const ready = await checkReady('http://localhost:8081');

    expect(ready.ready).toBe(false);
    expect(ready.checks.db).toBe('connection refused');
    expect(ready.checks.indexing).toBe('ok');
  });

  it('defaults missing checks to "unknown"', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({ ready: true }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    const ready = await checkReady('http://localhost:8081');

    expect(ready.ready).toBe(true);
    expect(ready.checks.db).toBe('unknown');
    expect(ready.checks.indexing).toBe('unknown');
  });

  it('defaults ready to false when missing', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({ checks: { db: 'ok', indexing: 'ok' } }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      ),
    );

    const ready = await checkReady('http://localhost:8081');

    expect(ready.ready).toBe(false);
  });

  it('constructs the correct /ready URL path', async () => {
    let requestedUrl = '';
    mockFetch(async (input: RequestInfo | URL) => {
      requestedUrl = typeof input === 'string' ? input : input.toString();
      return new Response(
        JSON.stringify({ ready: true, checks: { db: 'ok', indexing: 'ok' } }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      );
    });

    await checkReady('http://my-indexer:9090');

    expect(requestedUrl).toBe('http://my-indexer:9090/ready');
  });

  it('strips trailing slash from indexer URL', async () => {
    let requestedUrl = '';
    mockFetch(async (input: RequestInfo | URL) => {
      requestedUrl = typeof input === 'string' ? input : input.toString();
      return new Response(
        JSON.stringify({ ready: true, checks: { db: 'ok', indexing: 'ok' } }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      );
    });

    await checkReady('http://localhost:8081/');

    expect(requestedUrl).toBe('http://localhost:8081/ready');
  });

  it('throws NetworkError when fetch fails', async () => {
    mockFetch(async () => {
      throw new Error('Connection refused');
    });

    await expect(checkReady('http://localhost:8081')).rejects.toThrow(
      NetworkError,
    );

    try {
      await checkReady('http://localhost:8081');
    } catch (e) {
      expect(e).toBeInstanceOf(NetworkError);
      expect((e as NetworkError).message).toContain('Connection refused');
    }
  });

  it('throws TimeoutError when request exceeds timeout', async () => {
    mockFetch(async (_input: RequestInfo | URL, init?: RequestInit) => {
      return new Promise<Response>((_resolve, reject) => {
        if (init?.signal) {
          init.signal.addEventListener('abort', () => {
            reject(
              new DOMException('The operation was aborted.', 'AbortError'),
            );
          });
        }
      });
    });

    await expect(
      checkReady('http://localhost:8081', { timeout: 50 }),
    ).rejects.toThrow(TimeoutError);
  });

  it('times out when the body stalls after the headers arrive', async () => {
    mockFetch(stallingBodyFetch());
    await expect(
      checkReady('http://localhost:8081', { timeout: 50 }),
    ).rejects.toThrow(TimeoutError);
  }, 2000);

  it('reports a rate-limited answer as a failed check with its HTTP status', async () => {
    mockFetch(async () => jsonResponse({ error: 'rate limit exceeded' }, 429));
    const err = await checkReady('http://localhost:8081').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(NetworkError);
    expect((err as NetworkError).httpStatus).toBe(429);
  });

  it('reports not ready for a 503 even when the body says ready', async () => {
    mockFetch(async () =>
      jsonResponse({ ready: true, checks: { db: 'ok', indexing: 'ok' } }, 503),
    );
    const ready = await checkReady('http://localhost:8081');
    expect(ready.ready).toBe(false);
  });

  it('exports IndexerReadyResponse type correctly', () => {
    const _mock: IndexerReadyResponse = {
      ready: true,
      checks: { db: 'ok', indexing: 'ok' },
    };
    expect(_mock.ready).toBe(true);
  });
});
