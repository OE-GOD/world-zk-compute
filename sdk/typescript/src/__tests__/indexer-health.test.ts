/**
 * Tests for Client.indexerHealth()
 */
import { describe, it, expect, afterEach, vi } from 'vitest';
import { Client } from '../client';
import { ServiceHealthError, TimeoutError, NetworkError, WorldZKError } from '../errors';

// We mock the global fetch function to simulate indexer responses.
const originalFetch = globalThis.fetch;

function mockFetch(impl: typeof fetch) {
  globalThis.fetch = impl;
}

function restoreFetch() {
  globalThis.fetch = originalFetch;
}

describe('Client.indexerHealth', () => {
  afterEach(() => {
    restoreFetch();
    vi.useRealTimers();
  });

  it('returns typed health response when indexer is healthy', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          status: 'ok',
          last_indexed_block: 12345,
          total_results: 42,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      )
    );

    const client = new Client({ indexerUrl: 'http://localhost:8081' });
    const health = await client.indexerHealth();

    expect(health.status).toBe('ok');
    expect(health.lastIndexedBlock).toBe(12345);
    expect(health.totalResults).toBe(42);
  });

  it('throws ServiceHealthError when status is degraded', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({
          status: 'degraded',
          last_indexed_block: 100,
          total_results: 5,
        }),
        { status: 503, headers: { 'Content-Type': 'application/json' } }
      )
    );

    const client = new Client({ indexerUrl: 'http://localhost:8081' });

    await expect(client.indexerHealth()).rejects.toThrow(ServiceHealthError);

    try {
      await client.indexerHealth();
    } catch (e) {
      expect(e).toBeInstanceOf(ServiceHealthError);
      const err = e as ServiceHealthError;
      expect(err.status).toBe('degraded');
      expect(err.lastIndexedBlock).toBe(100);
      expect(err.totalResults).toBe(5);
      expect(err.message).toContain('degraded');
    }
  });

  it('throws when no indexer URL is configured', async () => {
    const client = new Client();
    await expect(client.indexerHealth()).rejects.toThrow(
      'Indexer URL is required'
    );
  });

  it('allows per-call indexerUrl override', async () => {
    let requestedUrl = '';
    mockFetch(async (input: RequestInfo | URL) => {
      requestedUrl = typeof input === 'string' ? input : input.toString();
      return new Response(
        JSON.stringify({
          status: 'ok',
          last_indexed_block: 1,
          total_results: 0,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      );
    });

    const client = new Client({ indexerUrl: 'http://default:8081' });
    await client.indexerHealth({ indexerUrl: 'http://override:9090' });

    expect(requestedUrl).toBe('http://override:9090/health');
  });

  it('uses the client-level indexerUrl by default', async () => {
    let requestedUrl = '';
    mockFetch(async (input: RequestInfo | URL) => {
      requestedUrl = typeof input === 'string' ? input : input.toString();
      return new Response(
        JSON.stringify({
          status: 'ok',
          last_indexed_block: 1,
          total_results: 0,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      );
    });

    const client = new Client({ indexerUrl: 'http://my-indexer:8081' });
    await client.indexerHealth();

    expect(requestedUrl).toBe('http://my-indexer:8081/health');
  });

  it('strips trailing slash from indexerUrl', async () => {
    let requestedUrl = '';
    mockFetch(async (input: RequestInfo | URL) => {
      requestedUrl = typeof input === 'string' ? input : input.toString();
      return new Response(
        JSON.stringify({
          status: 'ok',
          last_indexed_block: 1,
          total_results: 0,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      );
    });

    const client = new Client({ indexerUrl: 'http://my-indexer:8081/' });
    await client.indexerHealth();

    expect(requestedUrl).toBe('http://my-indexer:8081/health');
  });

  it('throws NetworkError when fetch fails', async () => {
    mockFetch(async () => {
      throw new Error('Connection refused');
    });

    const client = new Client({ indexerUrl: 'http://localhost:8081' });
    await expect(client.indexerHealth()).rejects.toThrow(NetworkError);
  });

  it('throws TimeoutError when request exceeds timeout', async () => {
    mockFetch(async (_input: RequestInfo | URL, init?: RequestInit) => {
      // Wait for the abort signal to fire
      return new Promise<Response>((_resolve, reject) => {
        if (init?.signal) {
          init.signal.addEventListener('abort', () => {
            const abortErr = new DOMException('The operation was aborted.', 'AbortError');
            reject(abortErr);
          });
        }
      });
    });

    const client = new Client({ indexerUrl: 'http://localhost:8081' });

    await expect(
      client.indexerHealth({ timeout: 50 })
    ).rejects.toThrow(TimeoutError);
  });

  it('defaults to 5000ms timeout', async () => {
    // No timeout option; fake timers check that the call times out at 5000 ms.
    vi.useFakeTimers();
    mockFetch(async (_input: RequestInfo | URL, init?: RequestInit) => {
      return new Promise<Response>((_resolve, reject) => {
        if (init?.signal) {
          init.signal.addEventListener('abort', () => {
            const abortErr = new DOMException('The operation was aborted.', 'AbortError');
            reject(abortErr);
          });
        }
      });
    });

    const client = new Client({ indexerUrl: 'http://localhost:8081' });

    let settled = false;
    const outcome = client.indexerHealth().then(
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

  it('handles missing fields gracefully', async () => {
    mockFetch(async () =>
      new Response(
        JSON.stringify({ status: 'ok' }),
        { status: 200, headers: { 'Content-Type': 'application/json' } }
      )
    );

    const client = new Client({ indexerUrl: 'http://localhost:8081' });
    const health = await client.indexerHealth();

    expect(health.status).toBe('ok');
    expect(health.lastIndexedBlock).toBe(0);
    expect(health.totalResults).toBe(0);
  });

  it('ServiceHealthError extends WorldZKError', async () => {
    const err = new ServiceHealthError('degraded', 100, 5);
    expect(err).toBeInstanceOf(WorldZKError);
    expect(err.name).toBe('ServiceHealthError');
    expect(err.status).toBe('degraded');
    expect(err.lastIndexedBlock).toBe(100);
    expect(err.totalResults).toBe(5);
    expect(err.message).toContain('degraded');
    expect(err.message).toContain('100');
    expect(err.message).toContain('5');
  });
});
