// Public Node.js SDK for Codex Mixin plugins (plugin API 1.0 and 1.1).
//
// Plugin authors implement handlers as `async ({ mixin, input }) => result`.
// Settings and credentials are only read from the wire in this adapter; handlers use:
//   mixin.option(key) / mixin.option(provider, key)
//   mixin.options() / mixin.options(provider)
//   mixin.account([provider])
//   mixin.config.get()
//   mixin.credentials.get(key) / has(key) / values() / status(slot)
//   mixin.auth.get()                            // read-only JSON projection of the bound auth session
//   mixin.auth.lock({ path: { id } }, fn)      // serialize auth session read/modify/write (API 1.1)
//   mixin.auth.set({ path: { id }, body })     // replace the bound auth session under the lease
//   mixin.auth.remove({ path: { id } })        // clear the bound auth session under the lease
//   mixin.app.log(level, message)
//   mixin.read('usage:summary', { period })   // requires plugin API 1.1 + host.read.usage_summary@1
//
// `serve({ activate, ... })` may declare activation-period reporting. After the
// gateway sends the `plugin.activated` notification, `activate({ mixin, signal })`
// runs with a read-only settings projection plus:
//   mixin.load(provider, { model: number | null })   // host.models.load@1
//   mixin.tag(provider, { model: string | null })    // host.models.tag@1
//   mixin.usage(provider, call)                      // host.usage.report@1
// `load_ttl_ms` in the notification is the host's per-load expiry, not an
// activation lifetime; the activation ends only on re-activation or disconnect.
// Those helpers never inherit credential/log/read access from handlers.
//
// API 1.1 also dispatches the gateway request hook:
//   handlers['gateway.on_request'] = async ({ mixin, input }) => ...
// where input is `{ body, provider_id, model_id }` and the reply is `{}` (no-op),
// `{ deny: true }`, or `{ body }`. Only top-level `messages`, `input`,
// `instructions` and `system` may differ in the replacement body.
import { randomBytes } from 'node:crypto';
import { createInterface } from 'node:readline';
import { AsyncLocalStorage } from 'node:async_hooks';

const SAFE_ERROR_CODES = new Set([
  'invalid_input',
  'permission_denied',
  'unsupported_version',
  'missing_capability',
  'runtime_unavailable',
  'rate_limited',
  'credential_expired',
  'call_expired',
  'conflict',
  'unavailable',
]);

const METHOD_CAPABILITIES = {
  'provider.prepare_request': 'provider.http@1',
  'provider.list_models': 'provider.http@1',
  'provider.fetch_quota': 'provider.http@1',
  'auth.begin': 'auth.browser@1',
  'auth.complete': 'auth.browser@1',
  'auth.refresh': 'auth.refresh@1',
  'probe.plan': 'probe.active@1',
  'probe.analyze': 'probe.active@1',
  'extension.attempt': 'observe.attempt@1',
  'extension.turn': 'observe.turn@1',
  'extension.tick': 'task.interval@1',
  'extension.migrate': 'state.own@1',
  'observer.on_turn_finished': 'observer.health@1',
  'agent.render_patches': 'agent.patches@1',
  'gateway.on_request': 'gateway.on_request@1',
  'ui.render': 'ui.view@1',
  'action.run': 'ui.action@1',
};

const HOST_METHOD_CAPABILITIES = {
  'host.log': 'host.log@1',
  'host.credentials.status': 'host.credentials.status@1',
  'host.read': 'host.read.usage_summary@1',
  'host.models.load': 'host.models.load@1',
  'host.models.tag': 'host.models.tag@1',
  'host.usage.report': 'host.usage.report@1',
  'host.auth.lock': 'host.auth.lock@1',
  'host.auth.unlock': 'host.auth.lock@1',
  'host.auth.set': 'host.auth.set@1',
  'host.auth.remove': 'host.auth.remove@1',
};

// Activation-period reporting capabilities are only accepted when serve() has
// an activate implementation; otherwise the plugin cannot honor them.
const ACTIVATION_CAPABILITIES = new Set([
  'host.models.load@1',
  'host.models.tag@1',
  'host.usage.report@1',
]);

// The gateway only dispatches this hook after negotiating plugin API 1.1, so a
// 1.0 handshake never accepts it even if the host lists it in `offered`.
const API_1_1_CAPABILITIES = new Set(['gateway.on_request@1']);

const LOG_LEVELS = new Set(['info', 'warn', 'error']);
const READ_NAMES = new Set(['usage:summary']);
const USAGE_PERIODS = new Set(['today', '7d', '30d']);
const USAGE_CALL_KEYS = new Set([
  'eventId', 'model', 'kind', 'input', 'output', 'cacheRead', 'cacheWrite', 'ms', 'status',
]);
const USAGE_CALL_NUMBER_KEYS = ['input', 'output', 'cacheRead', 'cacheWrite', 'ms'];
const DEFAULT_REVERSE_TIMEOUT_MS = 10_000;

export class MixinError extends Error {
  constructor(code, message, options = {}) {
    super(message ?? code);
    this.name = 'MixinError';
    this.code = code;
    this.retryable = Boolean(options.retryable);
    if (options.rpcCode !== undefined) this.rpcCode = options.rpcCode;
    if (options.stage) this.stage = options.stage;
    if (typeof options.committed === 'boolean') this.committed = options.committed;
  }
}

function cloneValue(value) {
  if (value === undefined) return undefined;
  return structuredClone(value);
}

function deepFreeze(value) {
  if (value && typeof value === 'object') {
    for (const key of Object.keys(value)) deepFreeze(value[key]);
    Object.freeze(value);
  }
  return value;
}

function own(obj, key) {
  return Boolean(obj) && Object.prototype.hasOwnProperty.call(obj, key);
}

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function snapshotDefaults(defaults) {
  if (!isPlainObject(defaults)) return {};
  const out = {};
  for (const key of Object.keys(defaults)) out[key] = cloneValue(defaults[key]);
  return out;
}

function buildSettings(wireParams, defaults) {
  const settings = snapshotDefaults(defaults);
  const wire = wireParams && isPlainObject(wireParams.settings) ? wireParams.settings : {};
  for (const key of Object.keys(wire)) {
    if (wire[key] !== undefined) settings[key] = cloneValue(wire[key]);
  }
  return settings;
}

function buildCredentials(wireParams) {
  const wire = wireParams && isPlainObject(wireParams.credentials) ? wireParams.credentials : {};
  const credentials = {};
  for (const key of Object.keys(wire)) {
    if (wire[key] !== undefined) credentials[key] = cloneValue(wire[key]);
  }
  return credentials;
}

function redactSecrets(message, credentials) {
  let text = String(message);
  for (const value of Object.values(credentials)) {
    const secret = typeof value === 'string' ? value : String(value);
    if (secret.length >= 4) text = text.split(secret).join('[redacted]');
  }
  return text;
}

function errorCode(err) {
  if (err && typeof err.code === 'string' && SAFE_ERROR_CODES.has(err.code)) return err.code;
  const message = err instanceof Error ? err.message : String(err ?? '');
  if (SAFE_ERROR_CODES.has(message)) return message;
  return 'unavailable';
}

function serializeError(err, options, context) {
  const code = errorCode(err);
  const rpcCode = err instanceof MixinError && Number.isInteger(err.rpcCode)
    ? err.rpcCode
    : -32000;
  let message;
  if (options.publicErrorMessage) {
    message = typeof options.publicErrorMessage === 'function'
      ? options.publicErrorMessage(err, code)
      : String(options.publicErrorMessage);
  } else if (context && context.apiMinor >= 1) {
    // API 1.1 never echoes raw handler error text; callers get the safe code.
    message = code;
  } else {
    message = err instanceof Error ? err.message : String(err);
    if (!message) message = code;
  }
  const data = { code, retryable: Boolean(err && err.retryable) };
  if (err && typeof err.stage === 'string') data.stage = err.stage;
  // API 1.1 only forwards an explicitly assigned boolean `committed`.
  if (context && context.apiMinor >= 1 && err && typeof err.committed === 'boolean') {
    data.committed = err.committed;
  }
  return { code: rpcCode, message, data };
}

function normalizeReverseError(error) {
  const data = isPlainObject(error?.data) ? error.data : {};
  const code = typeof data.code === 'string' && SAFE_ERROR_CODES.has(data.code)
    ? data.code
    : (error?.code === -32601 ? 'missing_capability' : 'unavailable');
  return new MixinError(code, `Host request failed: ${code}`, { retryable: Boolean(data.retryable) });
}

function createReverseRequester(options, transport) {
  const timeoutMs = Number.isFinite(options.reverseTimeoutMs) && options.reverseTimeoutMs > 0
    ? options.reverseTimeoutMs
    : DEFAULT_REVERSE_TIMEOUT_MS;
  return async function callHost(connection, method, params) {
    const requiredCap = HOST_METHOD_CAPABILITIES[method];
    if (!connection || connection.api.minor < 1) {
      throw new MixinError('missing_capability', `${requiredCap} requires plugin API 1.1`);
    }
    if (!requiredCap || !connection.accepted.has(requiredCap) || !connection.hostMethods.has(method)) {
      throw new MixinError('missing_capability', `${requiredCap || method} was not negotiated`);
    }
    if (!transport) {
      throw new MixinError('unavailable', `No host transport for ${method}`, { retryable: true });
    }
    try {
      return await transport.call(method, params, { timeoutMs });
    } catch (err) {
      if (err instanceof MixinError) throw err;
      throw normalizeReverseError(err);
    }
  };
}

function createRequestMixin({ connection, params, defaults, callHost }) {
  const settings = buildSettings(params, defaults);
  const credentials = buildCredentials(params);
  const boundProvider = typeof params?.provider_id === 'string' && params.provider_id
    ? params.provider_id
    : null;
  // account_ref is an opaque reference string for the bound provider only.
  const accountRef = typeof params?.account_ref === 'string' && params.account_ref.trim()
    ? params.account_ref
    : null;
  // auth_key names the one credential slot whose JSON session the host projects
  // to this request. No key or a missing key means no projection.
  const authKey = typeof params?.auth_key === 'string' && params.auth_key ? params.auth_key : null;
  // Lease state is scoped to the async context of one auth.lock call. It is
  // explicitly retired before unlock so detached async work cannot reuse it.
  const authLeaseStorage = new AsyncLocalStorage();

  const { assertProvider, option, options: optionsFor } = createConfigView({ settings, boundProvider });

  function account(provider) {
    if (provider === undefined || provider === null || provider === '') {
      // Only unambiguous when the request is bound to a single provider.
      return boundProvider && accountRef ? accountRef : undefined;
    }
    const name = assertProvider(provider);
    if (!accountRef || !boundProvider || name !== boundProvider) return undefined;
    return accountRef;
  }

  function parseAuthSession(value) {
    let parsed = value;
    if (typeof value === 'string') {
      try {
        parsed = JSON.parse(value);
      } catch {
        throw new MixinError('invalid_input', 'auth session is not valid JSON');
      }
    }
    if (!isPlainObject(parsed)) {
      throw new MixinError('invalid_input', 'auth session must be a JSON object');
    }
    return parsed;
  }

  function authGet() {
    const lease = authLeaseStorage.getStore();
    if (lease) {
      if (!lease.active) throw new MixinError('call_expired', 'auth lease has ended');
      return lease.projection;
    }
    if (!authKey || !own(credentials, authKey)) return undefined;
    return deepFreeze(parseAuthSession(credentials[authKey]));
  }

  function assertAuthHostMethod(method) {
    const requiredCap = HOST_METHOD_CAPABILITIES[method];
    if (!connection || connection.api.minor < 1) {
      throw new MixinError('missing_capability', `${requiredCap} requires plugin API 1.1`);
    }
    if (!requiredCap || !connection.accepted.has(requiredCap) || !connection.hostMethods.has(method)) {
      throw new MixinError('missing_capability', `${requiredCap || method} was not negotiated`);
    }
  }

  function assertAuthLockHost() {
    assertAuthHostMethod('host.auth.lock');
    assertAuthHostMethod('host.auth.unlock');
  }

  // A lock/update only proceeds when this call is bound to its single session
  // slot for the active provider and that session is a JSON object.
  function assertAuthBinding(pathSpec) {
    if (!isPlainObject(pathSpec) || !isPlainObject(pathSpec.path)
      || typeof pathSpec.path.id !== 'string' || !pathSpec.path.id.trim()) {
      throw new MixinError('invalid_input', 'auth path must be { path: { id } }');
    }
    if (!boundProvider || pathSpec.path.id !== boundProvider) {
      throw new MixinError('permission_denied', 'Auth is bound to the active provider');
    }
    if (!authKey || !own(credentials, authKey)) {
      throw new MixinError('permission_denied', 'auth session is not bound to this call');
    }
    const keys = Object.keys(credentials);
    if (keys.length !== 1 || keys[0] !== authKey) {
      throw new MixinError('permission_denied', 'auth session is not unique in this call');
    }
    parseAuthSession(credentials[authKey]);
  }

  function projectStoredSession(stored) {
    if (stored === null || stored === undefined || stored === '') return undefined;
    return deepFreeze(parseAuthSession(stored));
  }

  function normalizeAuthBody(body) {
    if (!isPlainObject(body)) {
      throw new MixinError('invalid_input', 'auth body must be a JSON object');
    }
    const proto = Object.getPrototypeOf(body);
    if (proto !== Object.prototype && proto !== null) {
      throw new MixinError('invalid_input', 'auth body must be a JSON object');
    }
    try {
      return JSON.parse(JSON.stringify(body));
    } catch {
      throw new MixinError('invalid_input', 'auth body must be JSON serializable');
    }
  }

  async function unlockQuietly(leaseId) {
    try {
      await invokeHost('host.auth.unlock', { lease_id: leaseId });
    } catch {
      // Cleanup failures must not hide the original lock/setup error.
    }
  }

  async function acquireLease() {
    const result = await invokeHost('host.auth.lock', {});
    const leaseId = isPlainObject(result) && typeof result.lease_id === 'string' && result.lease_id.trim()
      ? result.lease_id
      : null;
    if (!leaseId || !own(result, 'stored')) {
      if (leaseId) await unlockQuietly(leaseId);
      throw new MixinError('unavailable', 'host returned an invalid auth lease');
    }
    let projection;
    try {
      projection = projectStoredSession(result.stored);
    } catch (err) {
      await unlockQuietly(leaseId);
      throw err;
    }
    return {
      active: true,
      leaseId,
      stored: result.stored === undefined ? null : cloneValue(result.stored),
      projection,
    };
  }

  async function withAuthLease(run) {
    const existing = authLeaseStorage.getStore();
    if (existing) {
      if (!existing.active) throw new MixinError('call_expired', 'auth lease has ended');
      return run(existing);
    }
    const lease = await acquireLease();
    const leaseId = lease.leaseId;
    let primaryError = null;
    try {
      return await authLeaseStorage.run(lease, () => run(lease));
    } catch (err) {
      primaryError = err;
      throw err;
    } finally {
      lease.active = false;
      lease.leaseId = null;
      lease.stored = null;
      lease.projection = undefined;
      try {
        await invokeHost('host.auth.unlock', { lease_id: leaseId });
      } catch (unlockErr) {
        if (!primaryError) throw unlockErr;
      }
    }
  }

  function assertHostTrue(result) {
    if (!isPlainObject(result) || result.data !== true) {
      throw new MixinError('unavailable', 'host returned an invalid auth update result');
    }
    return { data: true };
  }

  async function applySet(lease, body) {
    const result = assertHostTrue(await invokeHost('host.auth.set', { lease_id: lease.leaseId, body }));
    lease.stored = cloneValue(body);
    lease.projection = deepFreeze(cloneValue(body));
    return result;
  }

  async function applyRemove(lease) {
    const result = assertHostTrue(await invokeHost('host.auth.remove', { lease_id: lease.leaseId }));
    lease.stored = null;
    lease.projection = undefined;
    return result;
  }

  async function authLock(pathSpec, callback) {
    if (typeof callback !== 'function') {
      throw new MixinError('invalid_input', 'auth.lock requires a callback function');
    }
    assertAuthLockHost();
    assertAuthBinding(pathSpec);
    return withAuthLease((lease) => callback(cloneValue(lease.stored)));
  }

  async function authSet(pathSpec) {
    assertAuthHostMethod('host.auth.set');
    const existing = authLeaseStorage.getStore();
    if (!existing) assertAuthLockHost();
    assertAuthBinding(pathSpec);
    const body = normalizeAuthBody(pathSpec.body);
    if (existing) {
      if (!existing.active) throw new MixinError('call_expired', 'auth lease has ended');
      return applySet(existing, body);
    }
    return withAuthLease((lease) => applySet(lease, body));
  }

  async function authRemove(pathSpec) {
    assertAuthHostMethod('host.auth.remove');
    const existing = authLeaseStorage.getStore();
    if (!existing) assertAuthLockHost();
    assertAuthBinding(pathSpec);
    if (existing) {
      if (!existing.active) throw new MixinError('call_expired', 'auth lease has ended');
      return applyRemove(existing);
    }
    return withAuthLease((lease) => applyRemove(lease));
  }

  function getCredential(key) {
    const name = String(key);
    return own(credentials, name) ? cloneValue(credentials[name]) : undefined;
  }

  async function invokeHost(method, reverseParams) {
    const callId = params && params.call_id;
    if (typeof callId !== 'string' || !callId.trim()) {
      throw new MixinError('permission_denied', 'host call requires an active plugin call');
    }
    return callHost(connection, method, { ...reverseParams, call_id: callId });
  }

  async function log(levelOrEntry, maybeMessage) {
    let level = levelOrEntry;
    let message = maybeMessage;
    if (isPlainObject(levelOrEntry) && maybeMessage === undefined) {
      const entry = isPlainObject(levelOrEntry.body) ? levelOrEntry.body : levelOrEntry;
      level = entry.level;
      message = entry.message;
    }
    if (!LOG_LEVELS.has(level)) {
      throw new MixinError('invalid_input', 'log level must be info, warn, or error');
    }
    if (typeof message !== 'string' || !message) {
      throw new MixinError('invalid_input', 'log message must be a non-empty string');
    }
    const safeMessage = redactSecrets(message, credentials);
    return invokeHost('host.log', { level, message: safeMessage });
  }

  async function credentialStatus(slot) {
    if (typeof slot !== 'string' || !slot) {
      throw new MixinError('invalid_input', 'credential slot must be a non-empty string');
    }
    return invokeHost('host.credentials.status', { slot });
  }

  async function read(name, rawParams) {
    if (!READ_NAMES.has(name)) {
      throw new MixinError('invalid_input', 'unsupported read name');
    }
    if (rawParams !== undefined && !isPlainObject(rawParams)) {
      throw new MixinError('invalid_input', 'read parameters must be an object');
    }
    const query = rawParams || {};
    const period = query.period === undefined ? 'today' : query.period;
    if (!USAGE_PERIODS.has(period)) {
      throw new MixinError('invalid_input', 'period must be today, 7d, or 30d');
    }
    return invokeHost('host.read', { name, params: { period } });
  }

  return Object.freeze({
    option,
    options: optionsFor,
    account,
    read,
    auth: Object.freeze({
      get: authGet,
      lock: authLock,
      set: authSet,
      remove: authRemove,
    }),
    config: Object.freeze({
      get() {
        return Object.freeze(optionsFor());
      },
    }),
    credentials: Object.freeze({
      get: getCredential,
      has(key) {
        return own(credentials, String(key));
      },
      values() {
        const out = {};
        for (const key of Object.keys(credentials)) out[key] = cloneValue(credentials[key]);
        return out;
      },
      status(slot) {
        return credentialStatus(slot);
      },
    }),
    app: Object.freeze({
      log,
    }),
  });
}

function createConfigView({ settings, boundProvider }) {
  function assertProvider(provider) {
    const name = String(provider);
    if (boundProvider && name !== boundProvider) {
      throw new MixinError('permission_denied', 'Settings are bound to the active provider');
    }
    return name;
  }

  function option(providerOrKey, maybeKey) {
    if (arguments.length >= 2) {
      const provider = assertProvider(providerOrKey);
      const key = String(maybeKey);
      if (boundProvider && own(settings, key)) return cloneValue(settings[key]);
      const nested = settings[provider];
      if (isPlainObject(nested) && own(nested, key)) return cloneValue(nested[key]);
      const dotted = `${provider}.${key}`;
      if (own(settings, dotted)) return cloneValue(settings[dotted]);
      return cloneValue(settings[key]);
    }
    return cloneValue(settings[providerOrKey]);
  }

  function options(provider) {
    const out = {};
    if (provider === undefined || provider === null || provider === '') {
      for (const key of Object.keys(settings)) out[key] = cloneValue(settings[key]);
      return out;
    }
    const name = assertProvider(provider);
    if (boundProvider) {
      for (const key of Object.keys(settings)) out[key] = cloneValue(settings[key]);
      return out;
    }
    const nested = settings[name];
    if (isPlainObject(nested)) {
      for (const key of Object.keys(nested)) out[key] = cloneValue(nested[key]);
      return out;
    }
    const prefix = `${name}.`;
    for (const key of Object.keys(settings)) {
      if (key.startsWith(prefix)) out[key.slice(prefix.length)] = cloneValue(settings[key]);
    }
    return out;
  }

  return { assertProvider, option, options };
}

function createActivationMixin({ record, params, defaults, transport, timeoutMs }) {
  const settings = buildSettings({ settings: params.settings }, defaults);
  const boundProvider = record.providerId;
  const view = createConfigView({ settings, boundProvider });

  function assertActive() {
    if (record.controller.signal.aborted) {
      throw new MixinError('call_expired', 'plugin activation has ended');
    }
  }

  function assertProvider(provider) {
    if (typeof provider !== 'string' || !provider.trim()) {
      throw new MixinError('invalid_input', 'provider must be a non-empty string');
    }
    if (provider !== boundProvider) {
      throw new MixinError('permission_denied', 'Reporting is bound to the active provider');
    }
    return provider;
  }

  async function callHost(method, wireParams) {
    assertActive();
    const connection = record.connection;
    const requiredCap = HOST_METHOD_CAPABILITIES[method];
    if (!connection || connection.api.minor < 1) {
      throw new MixinError('missing_capability', `${requiredCap} requires plugin API 1.1`);
    }
    if (!connection.accepted.has(requiredCap) || !connection.hostMethods.has(method)) {
      throw new MixinError('missing_capability', `${requiredCap} was not negotiated`);
    }
    if (!transport) {
      throw new MixinError('unavailable', `No host transport for ${method}`, { retryable: true });
    }
    try {
      return await transport.call(method, wireParams, { timeoutMs });
    } catch (err) {
      if (err instanceof MixinError) throw err;
      throw normalizeReverseError(err);
    }
  }

  function validateModelMap(value, kind, validateEntry) {
    const proto = isPlainObject(value) ? Object.getPrototypeOf(value) : undefined;
    if (!isPlainObject(value) || (proto !== Object.prototype && proto !== null)) {
      throw new MixinError('invalid_input', `${kind} must be an object mapping model to value`);
    }
    const out = {};
    for (const model of Object.keys(value)) {
      if (!model.trim()) {
        throw new MixinError('invalid_input', `${kind} model must be a non-empty string`);
      }
      validateEntry(value[model]);
      out[model] = cloneValue(value[model]);
    }
    return out;
  }

  function validateLoadEntry(value) {
    if (value === null) return;
    if (typeof value !== 'number' || !Number.isFinite(value) || value < 0) {
      throw new MixinError('invalid_input', 'load value must be a non-negative finite number or null');
    }
  }

  function validateTagEntry(value) {
    if (value === null || typeof value === 'string') return;
    throw new MixinError('invalid_input', 'tag value must be a string or null');
  }

  async function load(provider, loads) {
    const name = assertProvider(provider);
    const entries = validateModelMap(loads, 'loads', validateLoadEntry);
    return callHost('host.models.load', {
      activation_id: record.activationId,
      provider: name,
      loads: entries,
    });
  }

  async function tag(provider, tags) {
    const name = assertProvider(provider);
    const entries = validateModelMap(tags, 'tags', validateTagEntry);
    return callHost('host.models.tag', {
      activation_id: record.activationId,
      provider: name,
      tags: entries,
    });
  }

  async function usage(provider, call) {
    const name = assertProvider(provider);
    if (!isPlainObject(call)) {
      throw new MixinError('invalid_input', 'usage call must be an object');
    }
    for (const key of Object.keys(call)) {
      if (!USAGE_CALL_KEYS.has(key)) {
        throw new MixinError('invalid_input', `unsupported usage call field: ${key}`);
      }
    }
    for (const key of ['eventId', 'model', 'kind']) {
      if (typeof call[key] !== 'string' || !call[key].trim()) {
        throw new MixinError('invalid_input', `usage call ${key} must be a non-empty string`);
      }
    }
    for (const key of USAGE_CALL_NUMBER_KEYS) {
      const value = call[key];
      if (value !== undefined && (typeof value !== 'number' || !Number.isSafeInteger(value) || value < 0)) {
        throw new MixinError('invalid_input', `usage call ${key} must be a non-negative integer`);
      }
    }
    if (call.status !== undefined) {
      const status = call.status;
      // Mirrors report_store parse_status: code 0..65535 or a supported text status.
      const validCode = typeof status === 'number' && Number.isInteger(status) && status >= 0 && status <= 65535;
      const validText = status === 'ok' || status === 'error' || status === 'cancelled';
      if (!validCode && !validText) {
        throw new MixinError('invalid_input', 'usage call status must be an integer 0-65535 or ok/error/cancelled');
      }
    }
    const wireCall = {};
    for (const key of USAGE_CALL_KEYS) {
      if (call[key] !== undefined) wireCall[key] = cloneValue(call[key]);
    }
    return callHost('host.usage.report', {
      activation_id: record.activationId,
      provider: name,
      call: wireCall,
    });
  }

  return Object.freeze({
    option: view.option,
    options: view.options,
    config: Object.freeze({
      get() {
        return Object.freeze(view.options());
      },
    }),
    load,
    tag,
    usage,
  });
}

function resolveCapabilities(options) {
  if (Array.isArray(options.capabilities)) return new Set(options.capabilities);
  const m = options.manifest;
  if (m && typeof m === 'object') {
    return new Set([
      ...(Array.isArray(m.requires) ? m.requires : []),
      ...(Array.isArray(m.optional) ? m.optional : []),
    ]);
  }
  return new Set();
}

function createRuntime(options, transport, state) {
  const handlers = options.handlers || {};
  const capabilities = resolveCapabilities(options);
  const required = new Set(options.required || []);
  const actions = Array.isArray(options.actions) ? options.actions : [];
  const defaults = snapshotDefaults(options.defaults);
  const requireCallId = Boolean(options.requireCallId);
  let connection = null;
  const callHost = createReverseRequester(options, transport);

  return async function dispatch(method, rawParams) {
    const params = isPlainObject(rawParams) ? rawParams : {};
    if (!connection) {
      if (method !== 'plugin.handshake') {
        throw new MixinError('permission_denied', 'plugin is not negotiated');
      }
      const api = params.api;
      if (!api || api.major !== 1 || (api.minor !== 0 && api.minor !== 1)) {
        throw new MixinError('unsupported_version', 'Unsupported plugin API.');
      }
      const offeredInput = Array.isArray(params.offered) ? params.offered : [];
      const hasActivate = typeof options.activate === 'function';
      const offered = offeredInput.filter(
        (cap) => capabilities.has(cap)
          && (hasActivate || !ACTIVATION_CAPABILITIES.has(cap))
          && (api.minor >= 1 || !API_1_1_CAPABILITIES.has(cap)),
      );
      for (const cap of required) {
        if (!offered.includes(cap)) throw new MixinError('missing_capability', 'missing_capability');
      }
      if (typeof options.onHandshake === 'function') {
        await options.onHandshake({ params, accepted: offered });
      }
      const hostMethods = new Set();
      if (api.minor >= 1 && Array.isArray(params.host_methods)) {
        for (const name of params.host_methods) {
          if (typeof name === 'string' && HOST_METHOD_CAPABILITIES[name]) hostMethods.add(name);
        }
      }
      connection = { api, accepted: new Set(offered), hostMethods };
      if (state) state.apiMinor = api.minor;
      if (state) state.connection = connection;
      const reply = { api, accepted: offered };
      if (api.minor >= 1) {
        reply.implemented_methods = Object.keys(METHOD_CAPABILITIES).filter(
          (name) => connection.accepted.has(METHOD_CAPABILITIES[name]) && typeof handlers[name] === 'function',
        );
        reply.implemented_actions = connection.accepted.has('ui.action@1') ? actions.slice() : [];
      }
      return reply;
    }

    if (method === 'plugin.handshake') {
      throw new MixinError('permission_denied', 'plugin is already negotiated');
    }
    const handler = own(handlers, method) ? handlers[method] : null;
    if (typeof handler !== 'function') {
      throw new MixinError('unavailable', `Method not found: ${method}`, { rpcCode: -32601 });
    }
    const requiredCap = METHOD_CAPABILITIES[method];
    const callIdOk = typeof params.call_id === 'string' && params.call_id.trim().length > 0;
    if (!requiredCap || !connection.accepted.has(requiredCap) || ((connection.api.minor >= 1 || requireCallId) && !callIdOk)) {
      throw new MixinError('permission_denied', 'permission_denied');
    }
    const mixin = createRequestMixin({ connection, params, defaults, callHost });
    return handler({ mixin, input: params.input || {} });
  };
}

export function createPlugin(options = {}) {
  return createRuntime(options, options.transport || null, { apiMinor: 1 });
}

export function serve(options = {}) {
  const pending = new Map();
  const reversePrefix = randomBytes(6).toString('hex');
  let reverseSeq = 0;
  let stdinClosed = false;
  const state = { apiMinor: 1 };

  function writeLine(message) {
    process.stdout.write(`${JSON.stringify(message)}\n`);
  }

  function rejectAllPending(code, message) {
    for (const [id, entry] of pending) {
      clearTimeout(entry.timer);
      entry.reject(new MixinError(code, message, { retryable: true }));
      pending.delete(id);
    }
  }

  const transport = {
    call(method, params, { timeoutMs } = {}) {
      return new Promise((resolve, reject) => {
        if (stdinClosed) {
          reject(new MixinError('unavailable', 'plugin stdin is closed', { retryable: true }));
          return;
        }
        reverseSeq += 1;
        const id = `p:${reversePrefix}-${reverseSeq}`;
        const timer = setTimeout(() => {
          pending.delete(id);
          reject(new MixinError('unavailable', `${method} timed out`, { retryable: true }));
        }, timeoutMs || DEFAULT_REVERSE_TIMEOUT_MS);
        pending.set(id, { resolve, reject, timer });
        writeLine({ jsonrpc: '2.0', id, method, params });
      });
    },
  };

  const reverseTimeoutMs = Number.isFinite(options.reverseTimeoutMs) && options.reverseTimeoutMs > 0
    ? options.reverseTimeoutMs
    : DEFAULT_REVERSE_TIMEOUT_MS;
  const defaults = snapshotDefaults(options.defaults);
  let activation = null;

  function endActivation() {
    if (!activation) return;
    const current = activation;
    activation = null;
    current.controller.abort();
  }

  function handleActivation(rawParams) {
    if (typeof options.activate !== 'function') return;
    const params = isPlainObject(rawParams) ? rawParams : {};
    const activationId = typeof params.activation_id === 'string' && params.activation_id.trim()
      ? params.activation_id
      : null;
    const providerId = typeof params.provider_id === 'string' && params.provider_id.trim()
      ? params.provider_id
      : null;
    const connection = state.connection;
    if (!activationId || !providerId || !connection) return;
    endActivation();
    const record = {
      activationId,
      providerId,
      connection,
      controller: new AbortController(),
    };
    activation = record;
    const mixin = createActivationMixin({
      record,
      params,
      defaults,
      transport,
      timeoutMs: reverseTimeoutMs,
    });
    Promise.resolve()
      .then(() => options.activate({ mixin, signal: record.controller.signal }))
      .catch(() => {});
  }

  const dispatch = createRuntime(options, transport, state);
  const rl = createInterface({ input: process.stdin, crlfDelay: Infinity });

  rl.on('line', (line) => {
    if (!line.trim()) return;
    let req;
    try {
      req = JSON.parse(line);
    } catch {
      return;
    }
    if (!isPlainObject(req)) return;
    if (typeof req.method === 'string') {
      if (req.method === 'plugin.activated') {
        handleActivation(req.params || {});
        return;
      }
      void (async () => {
        try {
          const result = await dispatch(req.method, req.params || {});
          writeLine({ jsonrpc: '2.0', id: req.id, result: result === undefined ? null : result });
        } catch (err) {
          writeLine({ jsonrpc: '2.0', id: req.id, error: serializeError(err, options, state) });
        }
      })();
      return;
    }
    if (typeof req.id === 'string' && req.id.startsWith('p:')) {
      const entry = pending.get(req.id);
      if (!entry) return;
      pending.delete(req.id);
      clearTimeout(entry.timer);
      if (req.error) entry.reject(normalizeReverseError(req.error));
      else entry.resolve(req.result);
    }
  });

  rl.on('close', () => {
    stdinClosed = true;
    endActivation();
    rejectAllPending('unavailable', 'plugin stdin closed');
  });
  return dispatch;
}
