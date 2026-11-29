import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { TEEEventWatcher } from '../tee-event-watcher';
import type {
  WatchEventsOptions,
  WatchEventsCallback,
  TEEEventData,
  EventSubscription,
  ResultExpiredEvent,
} from '../tee-event-watcher';

// The watcher's viem clients get a stubbed watchContractEvent, so no test
// sends RPC requests. Each call is recorded; tests feed logs into its onLogs
// and errors into its onError.
interface WatchCall {
  transport: string;
  onLogs: (logs: unknown[]) => void;
  onError?: (error: Error) => void;
  unwatch: ReturnType<typeof vi.fn>;
}

const watchCalls = vi.hoisted(() => [] as WatchCall[]);

vi.mock('viem', async (importOriginal) => {
  const actual = await importOriginal<typeof import('viem')>();
  return {
    ...actual,
    createPublicClient: ((...args: Parameters<typeof actual.createPublicClient>) => {
      const client = actual.createPublicClient(...args);
      vi.spyOn(client, 'watchContractEvent').mockImplementation(((params: {
        onLogs: WatchCall['onLogs'];
        onError?: WatchCall['onError'];
      }) => {
        const unwatch = vi.fn();
        watchCalls.push({
          transport: client.transport.type,
          onLogs: params.onLogs,
          onError: params.onError,
          unwatch,
        });
        return unwatch;
      }) as never);
      return client;
    }) as typeof actual.createPublicClient,
  };
});

beforeEach(() => {
  watchCalls.length = 0;
});

function lastWatch(): WatchCall {
  const call = watchCalls[watchCalls.length - 1];
  if (!call) throw new Error('watchContractEvent was not called');
  return call;
}

function fakeLog(eventName: string, args: Record<string, unknown>) {
  return { eventName, args };
}

const RESULT_ID = `0x${'ab'.repeat(32)}` as const;
const OTHER_HASH = `0x${'cd'.repeat(32)}` as const;
const ACCOUNT = '0x70997970C51812dc3A010C7d01b50e0d17dc79C8' as const;

// Common test config
const httpConfig = {
  rpcUrl: 'http://localhost:8545',
  contractAddress: '0x5FbDB2315678afecb367f032d93F642f64180aa3' as const,
};

const wsConfig = {
  ...httpConfig,
  wsUrl: 'ws://localhost:8545',
};

// ---- Existing tests (preserved) ----

describe('TEEEventWatcher', () => {
  it('should be constructable with minimal config', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    expect(watcher).toBeInstanceOf(TEEEventWatcher);
    expect(watcher.isWatching).toBe(false);
  });

  it('should accept custom chainId', () => {
    const watcher = new TEEEventWatcher({ ...httpConfig, chainId: 1 });
    expect(watcher).toBeInstanceOf(TEEEventWatcher);
  });

  it('should register and unregister event handlers', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const handler = () => {};

    // Register
    const result = watcher.on('ResultSubmitted', handler);
    expect(result).toBe(watcher); // chainable

    // Unregister
    const result2 = watcher.off('ResultSubmitted', handler);
    expect(result2).toBe(watcher); // chainable
  });

  it('should support all event types in on()', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const noop = () => {};

    // These should all compile and run without errors
    watcher.on('ResultSubmitted', noop);
    watcher.on('ResultChallenged', noop);
    watcher.on('ResultFinalized', noop);
    watcher.on('ResultExpired', noop);
    watcher.on('DisputeResolved', noop);
    watcher.on('EnclaveRegistered', noop);
    watcher.on('EnclaveRevoked', noop);
  });

  it('should chain multiple on() calls', () => {
    const watcher = new TEEEventWatcher(httpConfig);

    const result = watcher
      .on('ResultSubmitted', () => {})
      .on('ResultChallenged', () => {})
      .on('ResultFinalized', () => {});

    expect(result).toBe(watcher);
  });

  it('should handle off() for non-existent handler gracefully', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    // Should not throw
    watcher.off('ResultSubmitted', () => {});
  });

  it('should handle off() for non-existent event gracefully', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    // Should not throw
    watcher.off('EnclaveRevoked', () => {});
  });

  it('should handle stop() when not started', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    // Should not throw
    watcher.stop();
    expect(watcher.isWatching).toBe(false);
  });
});

describe('TEEEventWatcher parseLog ResultExpired', () => {
  it('should parse a ResultExpired log via dispatch', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const received: ResultExpiredEvent[] = [];

    watcher.on('ResultExpired', (data) => {
      received.push(data);
    });
    watcher.start();

    // start() hands logs from watchContractEvent to dispatch().
    lastWatch().onLogs([fakeLog('ResultExpired', { resultId: RESULT_ID })]);
    expect(received).toEqual([{ resultId: RESULT_ID }]);
    watcher.stop();
  });

  it('should include ResultExpired in TEEEventName union', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const callback = vi.fn();
    const sub = watcher.watchEvents(callback, {
      eventTypes: ['ResultExpired'],
    });

    lastWatch().onLogs([fakeLog('ResultExpired', { resultId: RESULT_ID })]);
    expect(callback).toHaveBeenCalledOnce();
    expect(callback.mock.calls[0][0]).toEqual({
      event: 'ResultExpired',
      data: { resultId: RESULT_ID },
    });
    sub.unsubscribe();
  });

  it('should register and invoke ResultExpired handler', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const handler = vi.fn();

    const result = watcher.on('ResultExpired', handler);
    expect(result).toBe(watcher); // chainable
    watcher.start();

    const log = fakeLog('ResultExpired', { resultId: RESULT_ID });
    lastWatch().onLogs([log]);
    expect(handler).toHaveBeenCalledOnce();
    expect(handler).toHaveBeenCalledWith({ resultId: RESULT_ID }, log);

    const result2 = watcher.off('ResultExpired', handler);
    expect(result2).toBe(watcher); // chainable

    // A removed handler is not called again.
    lastWatch().onLogs([log]);
    expect(handler).toHaveBeenCalledOnce();
    watcher.stop();
  });

  it('should parse every event type and drop unknown events', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const callback = vi.fn();
    watcher.watchEvents(callback);

    lastWatch().onLogs([
      fakeLog('ResultSubmitted', {
        resultId: RESULT_ID,
        modelHash: OTHER_HASH,
        inputHash: RESULT_ID,
        submitter: ACCOUNT,
      }),
      fakeLog('ResultChallenged', { resultId: RESULT_ID, challenger: ACCOUNT }),
      fakeLog('ResultFinalized', { resultId: RESULT_ID }),
      fakeLog('ResultExpired', { resultId: RESULT_ID }),
      fakeLog('DisputeResolved', { resultId: RESULT_ID, proverWon: true }),
      fakeLog('EnclaveRegistered', { enclaveKey: ACCOUNT, enclaveImageHash: OTHER_HASH }),
      fakeLog('EnclaveRevoked', { enclaveKey: ACCOUNT }),
      fakeLog('OwnershipTransferred', { previousOwner: ACCOUNT, newOwner: ACCOUNT }),
    ]);

    expect(callback.mock.calls.map((c) => c[0])).toEqual([
      {
        event: 'ResultSubmitted',
        data: {
          resultId: RESULT_ID,
          modelHash: OTHER_HASH,
          inputHash: RESULT_ID,
          submitter: ACCOUNT,
        },
      },
      { event: 'ResultChallenged', data: { resultId: RESULT_ID, challenger: ACCOUNT } },
      { event: 'ResultFinalized', data: { resultId: RESULT_ID } },
      { event: 'ResultExpired', data: { resultId: RESULT_ID } },
      { event: 'DisputeResolved', data: { resultId: RESULT_ID, proverWon: true } },
      { event: 'EnclaveRegistered', data: { enclaveKey: ACCOUNT, enclaveImageHash: OTHER_HASH } },
      { event: 'EnclaveRevoked', data: { enclaveKey: ACCOUNT } },
    ]);
    watcher.unsubscribeAll();
  });
});

describe('TEEEventWatcher exports', () => {
  it('should export TEEEventWatcher class', async () => {
    const mod = await import('../index');
    expect(mod.TEEEventWatcher).toBeDefined();
  });
});

// ---- watchEvents() subscription tests ----

describe('TEEEventWatcher.hasWebSocket', () => {
  it('should return false when no wsUrl is provided', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    expect(watcher.hasWebSocket).toBe(false);
  });

  it('should return true when a ws:// URL is provided', () => {
    const watcher = new TEEEventWatcher(wsConfig);
    expect(watcher.hasWebSocket).toBe(true);
  });

  it('should return true when a wss:// URL is provided', () => {
    const watcher = new TEEEventWatcher({
      ...httpConfig,
      wsUrl: 'wss://mainnet.infura.io/ws/v3/abc123',
    });
    expect(watcher.hasWebSocket).toBe(true);
  });

  it('should return false when wsUrl is not a websocket URL', () => {
    const watcher = new TEEEventWatcher({
      ...httpConfig,
      wsUrl: 'http://localhost:8545',
    });
    expect(watcher.hasWebSocket).toBe(false);
  });
});

describe('TEEEventWatcher.activeSubscriptionCount', () => {
  it('should be 0 when no subscriptions exist', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    expect(watcher.activeSubscriptionCount).toBe(0);
  });
});

describe('TEEEventWatcher.watchEvents (HTTP fallback)', () => {
  let watcher: TEEEventWatcher;

  beforeEach(() => {
    vi.useFakeTimers();
    // Use HTTP-only config so watchEvents falls back to polling
    watcher = new TEEEventWatcher(httpConfig);
  });

  afterEach(() => {
    watcher.unsubscribeAll();
    vi.useRealTimers();
  });

  it('should return an EventSubscription with id and active=true', () => {
    const callback = vi.fn();
    const sub = watcher.watchEvents(callback);

    expect(sub).toBeDefined();
    expect(sub.id).toBeTruthy();
    expect(typeof sub.id).toBe('string');
    expect(sub.active).toBe(true);
    expect(lastWatch().transport).toBe('http');
  });

  it('should increment activeSubscriptionCount', () => {
    const callback = vi.fn();
    expect(watcher.activeSubscriptionCount).toBe(0);

    const sub1 = watcher.watchEvents(callback);
    expect(watcher.activeSubscriptionCount).toBe(1);

    const sub2 = watcher.watchEvents(callback);
    expect(watcher.activeSubscriptionCount).toBe(2);

    sub1.unsubscribe();
    expect(watcher.activeSubscriptionCount).toBe(1);

    sub2.unsubscribe();
    expect(watcher.activeSubscriptionCount).toBe(0);
  });

  it('should give each subscription a unique id', () => {
    const callback = vi.fn();
    const sub1 = watcher.watchEvents(callback);
    const sub2 = watcher.watchEvents(callback);
    const sub3 = watcher.watchEvents(callback);

    expect(sub1.id).not.toBe(sub2.id);
    expect(sub2.id).not.toBe(sub3.id);
    expect(sub1.id).not.toBe(sub3.id);
  });
});

describe('TEEEventWatcher.unsubscribe', () => {
  let watcher: TEEEventWatcher;

  beforeEach(() => {
    watcher = new TEEEventWatcher(httpConfig);
  });

  afterEach(() => {
    watcher.unsubscribeAll();
  });

  it('should deactivate the subscription via EventSubscription.unsubscribe()', () => {
    const callback = vi.fn();
    const sub = watcher.watchEvents(callback);

    expect(sub.active).toBe(true);
    sub.unsubscribe();
    expect(sub.active).toBe(false);
    expect(watcher.activeSubscriptionCount).toBe(0);
  });

  it('should deactivate the subscription via watcher.unsubscribe(id)', () => {
    const callback = vi.fn();
    const sub = watcher.watchEvents(callback);

    expect(sub.active).toBe(true);
    watcher.unsubscribe(sub.id);
    expect(sub.active).toBe(false);
    expect(watcher.activeSubscriptionCount).toBe(0);
  });

  it('should handle unsubscribing an already-unsubscribed subscription', () => {
    const callback = vi.fn();
    const sub = watcher.watchEvents(callback);

    sub.unsubscribe();
    // Should not throw
    sub.unsubscribe();
    watcher.unsubscribe(sub.id);
    expect(sub.active).toBe(false);
  });

  it('should handle unsubscribing a non-existent id', () => {
    // Should not throw
    watcher.unsubscribe('non_existent_id');
  });
});

describe('TEEEventWatcher.unsubscribeAll', () => {
  let watcher: TEEEventWatcher;

  beforeEach(() => {
    watcher = new TEEEventWatcher(httpConfig);
  });

  it('should stop all subscriptions', () => {
    const callback = vi.fn();
    const sub1 = watcher.watchEvents(callback);
    const sub2 = watcher.watchEvents(callback);
    const sub3 = watcher.watchEvents(callback);

    expect(watcher.activeSubscriptionCount).toBe(3);

    watcher.unsubscribeAll();

    expect(watcher.activeSubscriptionCount).toBe(0);
    expect(sub1.active).toBe(false);
    expect(sub2.active).toBe(false);
    expect(sub3.active).toBe(false);
  });

  it('should be safe to call when no subscriptions exist', () => {
    // Should not throw
    watcher.unsubscribeAll();
    expect(watcher.activeSubscriptionCount).toBe(0);
  });
});

describe('TEEEventWatcher WatchEventsOptions defaults', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('should default reconnect to true and maxRetries to 5', () => {
    vi.useFakeTimers();
    const watcher = new TEEEventWatcher(wsConfig);
    const errorCb = vi.fn();
    const sub = watcher.watchEvents(vi.fn(), undefined, errorCb);
    expect(lastWatch().transport).toBe('webSocket');

    // Each of the first 5 errors schedules a reconnect; the 6th gives up.
    for (let i = 0; i < 5; i++) {
      lastWatch().onError!(new Error('closed'));
      expect(errorCb).not.toHaveBeenCalled();
      vi.runOnlyPendingTimers();
    }
    expect(watchCalls).toHaveLength(6);

    lastWatch().onError!(new Error('closed'));
    expect(errorCb).toHaveBeenCalledOnce();
    expect(errorCb.mock.calls[0][0].message).toBe(
      'WebSocket connection failed after 5 retries: closed',
    );
    expect(sub.active).toBe(false);
  });

  it('should accept explicit options', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const callback = vi.fn();

    const sub = watcher.watchEvents(callback, {
      eventTypes: ['ResultSubmitted'],
      reconnect: false,
      maxRetries: 3,
    });
    expect(sub.active).toBe(true);
    sub.unsubscribe();
  });

  it('should accept partial options', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const callback = vi.fn();

    const sub = watcher.watchEvents(callback, { eventTypes: ['ResultFinalized'] });
    expect(sub.active).toBe(true);
    sub.unsubscribe();
  });
});

describe('TEEEventWatcher multiple simultaneous watchers', () => {
  let watcher: TEEEventWatcher;

  beforeEach(() => {
    watcher = new TEEEventWatcher(httpConfig);
  });

  afterEach(() => {
    watcher.unsubscribeAll();
  });

  it('should support multiple simultaneous subscriptions', () => {
    const cb1 = vi.fn();
    const cb2 = vi.fn();
    const cb3 = vi.fn();

    const sub1 = watcher.watchEvents(cb1, { eventTypes: ['ResultSubmitted'] });
    const sub2 = watcher.watchEvents(cb2, { eventTypes: ['ResultChallenged'] });
    const sub3 = watcher.watchEvents(cb3); // all events

    expect(sub1.active).toBe(true);
    expect(sub2.active).toBe(true);
    expect(sub3.active).toBe(true);
    expect(watcher.activeSubscriptionCount).toBe(3);
  });

  it('should allow unsubscribing one without affecting others', () => {
    const cb1 = vi.fn();
    const cb2 = vi.fn();

    const sub1 = watcher.watchEvents(cb1);
    const sub2 = watcher.watchEvents(cb2);

    sub1.unsubscribe();

    expect(sub1.active).toBe(false);
    expect(sub2.active).toBe(true);
    expect(watcher.activeSubscriptionCount).toBe(1);
  });
});

describe('TEEEventWatcher coexistence of start/stop and watchEvents', () => {
  it('should allow start() and watchEvents() to coexist', () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const callback = vi.fn();

    // start() uses the old API
    watcher.start();
    expect(watcher.isWatching).toBe(true);

    // watchEvents() creates an independent subscription
    const sub = watcher.watchEvents(callback);
    expect(sub.active).toBe(true);
    expect(watcher.activeSubscriptionCount).toBe(1);

    // stop() should not affect watchEvents subscriptions
    watcher.stop();
    expect(watcher.isWatching).toBe(false);
    expect(sub.active).toBe(true);
    expect(watcher.activeSubscriptionCount).toBe(1);

    // unsubscribe should not affect start/stop state
    sub.unsubscribe();
    expect(watcher.activeSubscriptionCount).toBe(0);
  });
});

describe('TEEEventWatcher WebSocket detection', () => {
  it('should not detect https:// as WebSocket', () => {
    const watcher = new TEEEventWatcher({
      ...httpConfig,
      wsUrl: 'https://secure.example.com',
    });
    expect(watcher.hasWebSocket).toBe(false);
  });
});

describe('TEEEventWatcher new type exports', () => {
  it('should export WatchEventsOptions type', async () => {
    // This is a compile-time check; if it imports, the type exists
    const _options: WatchEventsOptions = {
      eventTypes: ['ResultSubmitted'],
      reconnect: true,
      maxRetries: 3,
    };
    expect(_options.eventTypes).toEqual(['ResultSubmitted']);
  });

  it('should export WatchEventsCallback type', async () => {
    const _callback: WatchEventsCallback = (_event: TEEEventData) => {};
    expect(typeof _callback).toBe('function');
  });

  it('should export EventSubscription type', async () => {
    const watcher = new TEEEventWatcher(httpConfig);
    const sub: EventSubscription = watcher.watchEvents(() => {});
    expect(sub.id).toBeTruthy();
    expect(typeof sub.unsubscribe).toBe('function');
    sub.unsubscribe();
  });

  it('should export new types from index', async () => {
    const mod = await import('../index');
    // TEEEventWatcher is the main class export
    expect(mod.TEEEventWatcher).toBeDefined();
    // Type exports are verified at compile time, but we can verify
    // the class has the new method
    const watcher = new mod.TEEEventWatcher(httpConfig);
    expect(typeof watcher.watchEvents).toBe('function');
    expect(typeof watcher.unsubscribe).toBe('function');
    expect(typeof watcher.unsubscribeAll).toBe('function');
  });
});

describe('TEEEventWatcher event filtering via watchEvents options', () => {
  const logs = [
    fakeLog('ResultSubmitted', { resultId: RESULT_ID }),
    fakeLog('ResultChallenged', { resultId: RESULT_ID, challenger: ACCOUNT }),
    fakeLog('ResultFinalized', { resultId: RESULT_ID }),
    fakeLog('DisputeResolved', { resultId: RESULT_ID, proverWon: false }),
  ];

  function deliveredEvents(options: WatchEventsOptions): string[] {
    const watcher = new TEEEventWatcher(httpConfig);
    const callback = vi.fn();
    const sub = watcher.watchEvents(callback, options);
    lastWatch().onLogs(logs);
    sub.unsubscribe();
    return callback.mock.calls.map((c) => (c[0] as TEEEventData).event);
  }

  it('should accept empty eventTypes (all events)', () => {
    expect(deliveredEvents({ eventTypes: [] })).toEqual([
      'ResultSubmitted',
      'ResultChallenged',
      'ResultFinalized',
      'DisputeResolved',
    ]);
  });

  it('should accept single event type filter', () => {
    expect(deliveredEvents({ eventTypes: ['ResultSubmitted'] })).toEqual(['ResultSubmitted']);
  });

  it('should accept multiple event type filters', () => {
    expect(
      deliveredEvents({
        eventTypes: ['ResultSubmitted', 'ResultChallenged', 'DisputeResolved'],
      }),
    ).toEqual(['ResultSubmitted', 'ResultChallenged', 'DisputeResolved']);
  });
});

describe('TEEEventWatcher reconnection config', () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  // Fails the current watcher `times` times, running each scheduled reconnect.
  function failAndReconnect(times: number): void {
    for (let i = 0; i < times; i++) {
      lastWatch().onError!(new Error('closed'));
      vi.runOnlyPendingTimers();
    }
  }

  it('should accept reconnect=false to disable reconnection', () => {
    const watcher = new TEEEventWatcher(wsConfig);
    const errorCb = vi.fn();
    const sub = watcher.watchEvents(() => {}, { reconnect: false }, errorCb);

    lastWatch().onError!(new Error('closed'));
    expect(vi.getTimerCount()).toBe(0);
    expect(watchCalls).toHaveLength(1);
    expect(watchCalls[0].unwatch).toHaveBeenCalledOnce();
    expect(errorCb).toHaveBeenCalledOnce();
    expect(errorCb.mock.calls[0][0].message).toBe('WebSocket connection failed: closed');
    expect(sub.active).toBe(false);
  });

  it('should accept custom maxRetries', () => {
    const watcher = new TEEEventWatcher(wsConfig);
    const errorCb = vi.fn();
    const sub = watcher.watchEvents(() => {}, { maxRetries: 10 }, errorCb);

    failAndReconnect(10);
    expect(watchCalls).toHaveLength(11);
    expect(errorCb).not.toHaveBeenCalled();
    expect(sub.active).toBe(true);

    lastWatch().onError!(new Error('closed'));
    expect(errorCb).toHaveBeenCalledOnce();
    expect(errorCb.mock.calls[0][0].message).toBe(
      'WebSocket connection failed after 10 retries: closed',
    );
    expect(sub.active).toBe(false);
  });

  it('should accept maxRetries=0 to disable retries', () => {
    const watcher = new TEEEventWatcher(wsConfig);
    const errorCb = vi.fn();
    const sub = watcher.watchEvents(() => {}, { maxRetries: 0, reconnect: true }, errorCb);

    lastWatch().onError!(new Error('closed'));
    expect(vi.getTimerCount()).toBe(0);
    expect(watchCalls).toHaveLength(1);
    expect(errorCb).toHaveBeenCalledOnce();
    expect(errorCb.mock.calls[0][0].message).toBe(
      'WebSocket connection failed after 0 retries: closed',
    );
    expect(sub.active).toBe(false);
  });

  it('should reconnect after 1 s, then 2 s, and deliver logs from the new watcher', () => {
    const watcher = new TEEEventWatcher(wsConfig);
    const callback = vi.fn();
    watcher.watchEvents(callback);

    lastWatch().onError!(new Error('closed'));
    expect(watchCalls[0].unwatch).toHaveBeenCalledOnce();
    vi.advanceTimersByTime(999);
    expect(watchCalls).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(watchCalls).toHaveLength(2);
    expect(watchCalls[1].transport).toBe('webSocket');

    lastWatch().onError!(new Error('closed'));
    vi.advanceTimersByTime(1999);
    expect(watchCalls).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(watchCalls).toHaveLength(3);

    lastWatch().onLogs([fakeLog('ResultFinalized', { resultId: RESULT_ID })]);
    expect(callback).toHaveBeenCalledOnce();
    expect(callback.mock.calls[0][0]).toEqual({
      event: 'ResultFinalized',
      data: { resultId: RESULT_ID },
    });
    watcher.unsubscribeAll();
  });
});

describe('TEEEventWatcher error callback', () => {
  it('should call onError when the subscription gives up', () => {
    const watcher = new TEEEventWatcher(wsConfig);
    const errorCb = vi.fn();
    const sub = watcher.watchEvents(() => {}, { maxRetries: 0 }, errorCb);

    lastWatch().onError!(new Error('socket closed'));
    expect(errorCb).toHaveBeenCalledOnce();
    expect(errorCb.mock.calls[0][0]).toBeInstanceOf(Error);
    expect(errorCb.mock.calls[0][0].message).toContain('socket closed');
    expect(sub.active).toBe(false);
  });

  it('should work without an onError callback', () => {
    const watcher = new TEEEventWatcher(wsConfig);
    const sub = watcher.watchEvents(() => {}, { maxRetries: 0 });

    expect(() => lastWatch().onError!(new Error('socket closed'))).not.toThrow();
    expect(sub.active).toBe(false);
    expect(watcher.activeSubscriptionCount).toBe(0);
  });
});
