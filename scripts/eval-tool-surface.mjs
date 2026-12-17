#!/usr/bin/env node
// Evaluates Openoid MCP tool-surface arms (meta3, concrete40, all) against a
// task set. Node 22 built-ins only: `--provider mock` is deterministic and
// offline (self-test/CI); `openai` and `anthropic` call the vendors' tool
// search APIs with keys from the environment. See docs/tool-surface-eval.md.
import { createHash } from 'node:crypto';
import { readFile, writeFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
export const DEFAULT_TASKS_PATH = join(ROOT, 'scripts', 'eval-tool-surface.tasks.json');
export const DEFAULT_CATALOG_PATH = join(ROOT, 'scripts', 'eval-tool-surface.catalog.json');
export const DEFAULT_META_TOOLS = ['discover', 'inspect', 'run'];
export const DEFAULT_FALLBACK_TOOLS = ['discover', 'inspect', 'run'];
export const ARM_NAMES = ['meta3', 'concrete40', 'all'];
export const SELECTION_HEURISTIC =
  'Free-and-unique: free endpoints first; within each tier order by optional traffic weight desc then ' +
  'endpoint id asc; provider-diverse passes (one endpoint per provider per pass, then two, ...) until top N; ' +
  'paid endpoints only fill remaining slots. Deterministic with no traffic file; pass --traffic <json> to ' +
  'weight by traffic.';

const STOPWORDS = new Set(['the', 'and', 'for', 'with', 'all', 'any', 'how', 'can', 'you']);
const EMPTY_SCHEMA = { type: 'object', properties: {}, additionalProperties: true };

// ---------------------------------------------------------------------------
// Catalog and discovery (JS port of gateway/src/registry.rs::discover scoring)

export function normalizeCatalog(raw, { source = 'unknown' } = {}) {
  if (!raw) throw new Error('catalog is empty');
  const endpointsRaw = Array.isArray(raw)
    ? raw
    : Array.isArray(raw.endpoints)
      ? raw.endpoints
      : Array.isArray(raw.items)
        ? raw.items
        : null;
  if (!endpointsRaw) throw new Error('catalog has no endpoints/items array');
  const rawProviders = Array.isArray(raw.providers) ? raw.providers : [];
  const providerMap = new Map();
  for (const p of rawProviders) {
    if (!p || typeof p !== 'object' || !p.id) continue;
    providerMap.set(p.id, {
      id: p.id,
      name: p.name || p.id,
      description: p.description || `Endpoints from ${p.id}`,
    });
  }
  const seen = new Set();
  const endpoints = [];
  for (const e of endpointsRaw) {
    if (!e || typeof e !== 'object' || !e.id || e.retired === true) continue;
    if (seen.has(e.id)) continue;
    seen.add(e.id);
    const provider = e.provider ?? e.provider_id ?? 'unknown';
    const priceMicros = Number.isFinite(e.price_micros) ? e.price_micros : 0;
    const free =
      typeof e.free === 'boolean'
        ? e.free
        : priceMicros === 0 || (Array.isArray(e.tags) && e.tags.includes('free'));
    const inputSchema =
      e.input_schema && typeof e.input_schema === 'object' ? e.input_schema : EMPTY_SCHEMA;
    const required = Array.isArray(e.required)
      ? e.required
      : Array.isArray(inputSchema.required)
        ? inputSchema.required
        : [];
    endpoints.push({
      id: e.id,
      provider,
      name: e.name || e.id,
      description: e.description || '',
      category: e.category || '',
      tags: Array.isArray(e.tags) ? e.tags : [],
      keywords: Array.isArray(e.keywords) ? e.keywords : [],
      aliases: Array.isArray(e.aliases) ? e.aliases : [],
      price_micros: priceMicros,
      free,
      kind: e.kind || 'unknown',
      input_schema: inputSchema,
      required,
      repo_id: e.repo_id || null,
    });
    if (!providerMap.has(provider)) {
      providerMap.set(provider, {
        id: provider,
        name: provider,
        description: `Endpoints from ${provider}`,
      });
    }
  }
  endpoints.sort((a, b) => a.id.localeCompare(b.id));
  const providers = [...providerMap.values()].sort((a, b) => a.id.localeCompare(b.id));
  const byId = new Map(endpoints.map((ep) => [ep.id, ep]));
  const byRepoId = new Map(
    endpoints.filter((ep) => ep.repo_id).map((ep) => [ep.repo_id, ep]),
  );
  return {
    source,
    generated_at: raw.generated_at || null,
    endpoints,
    providers,
    providerMap,
    byId,
    byRepoId,
  };
}

function norm(value) {
  let out = '';
  let inGap = false;
  for (const ch of value) {
    if (/[a-z0-9]/.test(ch)) {
      out += ch;
      inGap = false;
    } else {
      if (!inGap) out += ' ';
      inGap = true;
    }
  }
  return out;
}

function escapeRegex(value) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

export function slugify(raw) {
  let out = '';
  let inGap = false;
  for (const ch of raw) {
    if (/[a-z0-9]/.test(ch)) {
      out += ch;
      inGap = false;
    } else if (!inGap) {
      out += '_';
      inGap = true;
    }
  }
  return out;
}

export function normalizeEndpointId(input) {
  const lower = String(input ?? '').trim().toLowerCase();
  const at = lower.indexOf('--');
  if (at < 0) return null;
  let slug = slugify(lower.slice(0, at));
  if (slug === 'yahoo_finance_free') slug = 'yahoo_finance';
  let operation = lower.slice(at + 2);
  if (operation.startsWith('~')) operation = operation.slice(1);
  operation = operation.replace(/-/g, '_');
  if (!slug || !operation) return null;
  return `${slug}--${operation}`;
}

export function resolveEndpoint(catalog, input) {
  const trimmed = String(input ?? '').trim();
  if (!trimmed) return null;
  const exact = catalog.byId.get(trimmed);
  if (exact) return exact;
  const alias = catalog.byRepoId?.get(trimmed);
  if (alias) return alias;
  const normalized = normalizeEndpointId(trimmed);
  return normalized ? catalog.byId.get(normalized) ?? null : null;
}

export function card(ep) {
  return {
    id: ep.id,
    provider: ep.provider,
    name: ep.name,
    description: ep.description,
    category: ep.category,
    tags: ep.tags,
    price_micros: ep.price_micros,
    price_usd: ep.price_micros / 1_000_000,
    free: ep.free,
    required: ep.required,
  };
}

export function scoreEndpoint(ep, query) {
  const q = String(query ?? '').trim().toLowerCase();
  if (!q) return { score: 0, matched: [] };
  const tokens = q
    .split(/[^a-z0-9]/)
    .filter((t) => t.length > 2 && !STOPWORDS.has(t));
  const regexes = tokens.map((t) => new RegExp(`\\b${escapeRegex(t)}\\b`));
  const name = norm(ep.name.toLowerCase());
  const desc = norm(ep.description.toLowerCase());
  const id = norm(ep.id.toLowerCase());
  const tags = norm(ep.tags.join(' ').toLowerCase());
  const keywords = norm(ep.keywords.join(' ').toLowerCase());
  const aliases = norm(ep.aliases.join(' ').toLowerCase());
  let score = 0;
  const matched = [];
  if (name.includes(q)) score += 6;
  if (desc.includes(q)) score += 3;
  if (id.includes(q)) score += 2;
  for (let i = 0; i < tokens.length; i += 1) {
    const re = regexes[i];
    let hit = false;
    if (re.test(name)) {
      score += 3;
      hit = true;
    }
    if (re.test(tags)) {
      score += 2;
      hit = true;
    }
    if (re.test(keywords)) {
      score += 2;
      hit = true;
    }
    if (re.test(aliases)) {
      score += 2;
      hit = true;
    }
    if (re.test(ep.category)) {
      score += 2;
      hit = true;
    }
    if (re.test(desc)) {
      score += 1;
      hit = true;
    }
    if (hit) matched.push(tokens[i]);
  }
  return { score, matched };
}

export function discoverCatalog(catalog, query = {}) {
  const q = String(query.query ?? '').trim().toLowerCase();
  const provider = query.provider || undefined;
  const category = query.category || undefined;
  const tag = query.tag || undefined;
  const scored = [];
  for (const ep of catalog.endpoints) {
    if (provider && ep.provider !== provider) continue;
    if (category && ep.category !== category) continue;
    if (tag && !ep.tags.includes(tag)) continue;
    if (!q) {
      scored.push({ ep, score: 0, matched: [] });
      continue;
    }
    const result = scoreEndpoint(ep, q);
    if (result.score > 0) scored.push({ ep, ...result });
  }
  scored.sort(
    (a, b) =>
      b.score - a.score ||
      a.ep.price_micros - b.ep.price_micros ||
      a.ep.id.localeCompare(b.ep.id),
  );
  const offset = Math.max(0, Number.isInteger(query.offset) ? query.offset : 0);
  const rawLimit = Number.isInteger(query.limit) ? query.limit : 0;
  const limit = rawLimit === 0 ? 20 : Math.min(200, Math.max(1, rawLimit));
  const total = scored.length;
  const items = scored.slice(offset, offset + limit).map(({ ep, score, matched }) => ({
    ...card(ep),
    score,
    matched,
  }));
  return { total, count: items.length, offset, limit, items };
}

export function inspectEndpoint(catalog, endpoint) {
  const ep = resolveEndpoint(catalog, endpoint);
  if (!ep) return null;
  const providerInfo =
    catalog.providerMap.get(ep.provider) || {
      id: ep.provider,
      name: ep.provider,
      description: '',
    };
  return {
    ...card(ep),
    input_schema: ep.input_schema,
    request: null,
    provider_info: providerInfo,
  };
}

// ---------------------------------------------------------------------------
// Arm builders and tool definitions

export function safeToolName(endpointId) {
  const clean = String(endpointId).replace(/[^a-zA-Z0-9_-]/g, '_');
  if (clean.length <= 64) return clean;
  const hash = createHash('sha1').update(String(endpointId)).digest('hex').slice(0, 8);
  return `${clean.slice(0, 55)}_${hash}`;
}

export function sanitizeNamespace(providerId) {
  const clean = String(providerId).replace(/[^a-zA-Z0-9_-]/g, '_');
  if (clean.length <= 64) return clean;
  const hash = createHash('sha1').update(String(providerId)).digest('hex').slice(0, 8);
  return `${clean.slice(0, 55)}_${hash}`;
}

export function metaToolDefinition(name) {
  const base = {
    kind: 'meta',
    name,
    deferred: false,
    endpointId: null,
  };
  if (name === 'discover') {
    return {
      ...base,
      description:
        'Search the Openoid catalog for endpoints by need. Returns ranked endpoint cards ' +
        '(without input schemas); call inspect on the chosen id before running it.',
      inputSchema: {
        type: 'object',
        additionalProperties: false,
        required: ['query'],
        properties: {
          query: {
            type: 'string',
            description:
              "What you need, e.g. 'stock quote for AAPL' or 'weather forecast'.",
          },
          limit: { type: 'integer', minimum: 1, maximum: 50, default: 10 },
          provider: {
            type: 'string',
            description: "Optional provider id filter, e.g. 'nasdaq'.",
          },
        },
      },
    };
  }
  if (name === 'inspect') {
    return {
      ...base,
      description:
        "Fetch one endpoint's authoritative input_schema, description, tags and provider " +
        'info. Always inspect before run.',
      inputSchema: {
        type: 'object',
        additionalProperties: false,
        required: ['endpoint'],
        properties: {
          endpoint: {
            type: 'string',
            description:
              "Canonical endpoint id from discover, e.g. 'nasdaq--get_stock_quote'.",
          },
        },
      },
    };
  }
  if (/^run(_read|_write)?$/.test(name)) {
    return {
      ...base,
      description:
        'Run one endpoint with input matching the input_schema returned by inspect. Free ' +
        'and keyless; returns {run_id, status, endpoint, elapsed_ms, output} or an error object.',
      inputSchema: {
        type: 'object',
        additionalProperties: false,
        required: ['endpoint'],
        properties: {
          endpoint: { type: 'string', description: 'Endpoint id from discover or inspect.' },
          input: {
            type: 'object',
            description:
              "Arguments matching the endpoint's input_schema. Defaults to {}.",
          },
          idempotency_key: {
            type: 'string',
            description:
              'Optional idempotency key; repeats with the same key replay the first result.',
          },
        },
      },
    };
  }
  return {
    ...base,
    description: `Openoid meta tool ${name}.`,
    inputSchema: {
      type: 'object',
      properties: {},
      additionalProperties: true,
    },
  };
}

export function endpointToolDefinition(ep, { deferred = true } = {}) {
  return {
    kind: 'endpoint',
    name: safeToolName(ep.id),
    endpointId: ep.id,
    provider: ep.provider,
    description: ep.description
      ? `${ep.description} (provider: ${ep.provider})`
      : `${ep.name} (provider: ${ep.provider})`,
    inputSchema: ep.input_schema || EMPTY_SCHEMA,
    deferred,
  };
}

export function selectTopEndpoints(endpoints, { top = 40, traffic = {} } = {}) {
  if (!Number.isInteger(top) || top <= 0) throw new Error('top must be a positive integer');
  if (!traffic || typeof traffic !== 'object' || Array.isArray(traffic)) {
    throw new Error('traffic weights must be a JSON object of endpoint id -> number');
  }
  const weightOf = (ep) => {
    const w = traffic[ep.id];
    if (w === undefined) return 0;
    if (typeof w !== 'number' || !Number.isFinite(w) || w < 0) {
      throw new Error(`traffic weight for ${ep.id} must be a non-negative number`);
    }
    return w;
  };
  const rank = (a, b) => {
    const fa = a.free ? 1 : 0;
    const fb = b.free ? 1 : 0;
    if (fa !== fb) return fb - fa;
    const wa = weightOf(a);
    const wb = weightOf(b);
    if (wa !== wb) return wb - wa;
    return a.id.localeCompare(b.id);
  };
  const diverse = (candidates, wanted, already = new Set()) => {
    const sorted = [...candidates].sort(rank);
    const picked = [];
    const providerCounts = new Map();
    for (const id of already) {
      const ep = endpoints.find((candidate) => candidate.id === id);
      if (ep) providerCounts.set(ep.provider, (providerCounts.get(ep.provider) || 0) + 1);
    }
    let pass = 1;
    while (picked.length < wanted) {
      let added = 0;
      for (const ep of sorted) {
        if (picked.length >= wanted) break;
        if (picked.includes(ep.id) || already.has(ep.id)) continue;
        const count = providerCounts.get(ep.provider) || 0;
        if (count >= pass) continue;
        picked.push(ep.id);
        providerCounts.set(ep.provider, count + 1);
        added += 1;
      }
      if (added === 0) break;
      pass += 1;
    }
    return picked;
  };
  const free = endpoints.filter((ep) => ep.free);
  const paid = endpoints.filter((ep) => !ep.free);
  const pickedFree = diverse(free, top);
  let picked = pickedFree;
  if (picked.length < top) {
    picked = picked.concat(diverse(paid, top - picked.length, new Set(pickedFree)));
  }
  const rankById = new Map(
    [...endpoints].sort(rank).map((ep, index) => [ep.id, index]),
  );
  const byId = new Map(endpoints.map((ep) => [ep.id, ep]));
  return picked
    .map((id) => byId.get(id))
    .sort((a, b) => rankById.get(a.id) - rankById.get(b.id));
}

export function buildArm(name, catalog, options = {}) {
  if (!ARM_NAMES.includes(name)) {
    throw new Error(`unknown arm "${name}"; expected one of ${ARM_NAMES.join(', ')}`);
  }
  const metaTools = options.metaTools || DEFAULT_META_TOOLS;
  const fallbackTools = options.fallbackTools || DEFAULT_FALLBACK_TOOLS;
  const top = options.top ?? 40;
  if (name === 'meta3') {
    const tools = metaTools.map((toolName) => metaToolDefinition(toolName));
    return {
      name,
      tools,
      toolCount: tools.length,
      concreteToolCount: 0,
      deferredToolCount: 0,
      fallbackTools: [],
      concreteToolIds: new Set(),
      topEndpointIds: [],
    };
  }
  if (name === 'concrete40') {
    const selected = selectTopEndpoints(catalog.endpoints, {
      top,
      traffic: options.traffic || {},
    });
    const concrete = selected.map((ep) => endpointToolDefinition(ep, { deferred: true }));
    const fallback = fallbackTools.map((toolName) => metaToolDefinition(toolName));
    const tools = [...concrete, ...fallback];
    return {
      name,
      tools,
      toolCount: tools.length,
      concreteToolCount: concrete.length,
      deferredToolCount: concrete.length,
      fallbackTools,
      concreteToolIds: new Set(selected.map((ep) => ep.id)),
      topEndpointIds: selected.map((ep) => ep.id),
    };
  }
  const cap =
    Number.isInteger(options.allLimit) && options.allLimit > 0
      ? Math.min(options.allLimit, catalog.endpoints.length)
      : catalog.endpoints.length;
  const endpoints = catalog.endpoints.slice(0, cap);
  const tools = endpoints.map((ep) => endpointToolDefinition(ep, { deferred: true }));
  return {
    name,
    tools,
    toolCount: tools.length,
    concreteToolCount: tools.length,
    deferredToolCount: tools.length,
    fallbackTools: [],
    concreteToolIds: new Set(endpoints.map((ep) => ep.id)),
    topEndpointIds: [],
  };
}

// ---------------------------------------------------------------------------
// Token estimates and provider-specific tool encodings

export function estimateTokens(value) {
  return Math.ceil(String(value).length / 4);
}

export function useVendorToolSearch(provider, arm, options = {}) {
  if (provider === 'mock') return false;
  if (options.toolSearch === 'on') return true;
  if (options.toolSearch === 'off') return false;
  return arm.tools.some((tool) => tool.deferred);
}

function functionTool(tool, { defer = false } = {}) {
  const out = {
    type: 'function',
    name: tool.name,
    description: tool.description,
    parameters: tool.inputSchema,
  };
  if (defer) out.defer_loading = true;
  return out;
}

export function encodeOpenAITools(arm, catalog, options = {}) {
  const useSearch = useVendorToolSearch('openai', arm, options);
  const shape = options.openaiShape || 'namespace';
  const tools = [];
  if (shape === 'function') {
    for (const tool of arm.tools) {
      tools.push(functionTool(tool, { defer: useSearch && tool.deferred }));
    }
  } else {
    const namespaces = new Map();
    const usedNames = new Set();
    for (const tool of arm.tools) {
      if (tool.kind === 'meta') {
        tools.push(functionTool(tool, { defer: useSearch && tool.deferred }));
        continue;
      }
      let nsName = sanitizeNamespace(tool.provider);
      if (usedNames.has(nsName) && !namespaces.has(tool.provider)) {
        const hash = createHash('sha1').update(tool.provider).digest('hex').slice(0, 8);
        nsName = `${nsName.slice(0, 55)}_${hash}`;
      }
      usedNames.add(nsName);
      if (!namespaces.has(tool.provider)) {
        const provider =
          catalog?.providerMap?.get(tool.provider) || {
            id: tool.provider,
            name: tool.provider,
            description: `Endpoints from ${tool.provider}`,
          };
        namespaces.set(tool.provider, {
          type: 'namespace',
          name: nsName,
          description:
            provider.description || `Openoid data endpoints from ${provider.name || tool.provider}`,
          tools: [],
        });
      }
      namespaces.get(tool.provider).tools.push(
        functionTool(tool, { defer: useSearch && tool.deferred }),
      );
    }
    tools.push(...namespaces.values());
  }
  if (useSearch) tools.push({ type: 'tool_search' });
  return tools;
}

export function encodeAnthropicTools(arm, options = {}) {
  const useSearch = useVendorToolSearch('anthropic', arm, options);
  const variant = options.anthropicToolSearch === 'regex' ? 'regex' : 'bm25';
  const tools = [];
  if (useSearch) {
    tools.push({
      type: `tool_search_tool_${variant}_20251119`,
      name: `tool_search_tool_${variant}`,
    });
  }
  for (const tool of arm.tools) {
    const out = {
      name: tool.name,
      description: tool.description,
      input_schema: tool.inputSchema,
    };
    if (useSearch && tool.deferred) out.defer_loading = true;
    tools.push(out);
  }
  return tools;
}

function visibleOpenAITools(encoded) {
  const out = [];
  for (const tool of encoded) {
    if (tool.type === 'tool_search') {
      out.push(tool);
    } else if (tool.type === 'namespace') {
      const visibleFunctions = (tool.tools || []).filter((fn) => !fn.defer_loading);
      if (visibleFunctions.length === 0) {
        out.push({ type: 'namespace', name: tool.name, description: tool.description });
      } else {
        out.push({ ...tool, tools: visibleFunctions });
      }
    } else {
      if (!tool.defer_loading) out.push(tool);
    }
  }
  return out;
}

function visibleAnthropicTools(encoded) {
  return encoded.filter(
    (tool) =>
      String(tool.type || '').startsWith('tool_search_tool') || !tool.defer_loading,
  );
}

export function estimateArmToolTokens(arm, { provider = 'mock', catalog, options = {} } = {}) {
  let encoded;
  let initial;
  if (provider === 'openai') {
    encoded = encodeOpenAITools(arm, catalog, options);
    initial = useVendorToolSearch('openai', arm, options)
      ? visibleOpenAITools(encoded)
      : encoded;
  } else if (provider === 'anthropic') {
    encoded = encodeAnthropicTools(arm, options);
    initial = useVendorToolSearch('anthropic', arm, options)
      ? visibleAnthropicTools(encoded)
      : encoded;
  } else {
    encoded = arm.tools.map((tool) => functionTool(tool));
    initial = encoded;
  }
  const fullJson = JSON.stringify(encoded);
  const initialJson = JSON.stringify(initial);
  return {
    provider,
    useVendorToolSearch: provider !== 'mock' && useVendorToolSearch(provider, arm, options),
    canonicalToolCount: arm.toolCount,
    encodedToolCount: encoded.length,
    fullBytes: Buffer.byteLength(fullJson, 'utf8'),
    fullTokens: Math.ceil(Buffer.byteLength(fullJson, 'utf8') / 4),
    initialBytes: Buffer.byteLength(initialJson, 'utf8'),
    initialTokens: Math.ceil(Buffer.byteLength(initialJson, 'utf8') / 4),
  };
}

// ---------------------------------------------------------------------------
// Provider adapters

function systemPrompt(arm) {
  const base =
    'You are answering tasks about the Openoid data gateway. Choose and call the single tool ' +
    'that best answers the user request. Act immediately: no questions, no long explanations.';
  if (arm.name === 'meta3') {
    return (
      base +
      ' Use discover to find candidate endpoints, inspect the chosen endpoint, then call run ' +
      'with the chosen endpoint id. The run call is your final answer.'
    );
  }
  if (arm.name === 'concrete40') {
    return (
      base +
      ' Prefer calling a concrete endpoint tool directly when it matches the request. If no ' +
      'concrete tool fits, use the discover fallback and then run the chosen endpoint.'
    );
  }
  return base + ' Each function is one Openoid endpoint; call the function that best matches.';
}

function resolveToolCallName(arm, rawName) {
  const name = String(rawName || '');
  if (arm.tools.some((tool) => tool.name === name)) return name;
  const dot = name.lastIndexOf('.');
  if (dot >= 0) {
    const tail = name.slice(dot + 1);
    if (arm.tools.some((tool) => tool.name === tail)) return tail;
  }
  return name;
}

function createToolContext(catalog, arm, task) {
  const endpointByToolName = new Map();
  for (const tool of arm.tools) {
    if (tool.kind === 'endpoint') endpointByToolName.set(tool.name, tool.endpointId);
  }
  const state = { selectedEndpoint: null, toolCalls: [], lastResult: null };
  const simulatedRun = (endpoint) => ({
    run_id: `eval_${task.id}`,
    status: 'ok',
    endpoint,
    elapsed_ms: 0,
    output: { simulated: true, note: 'eval harness does not execute upstream data calls' },
  });
  const execute = (toolName, args = {}) => {
    state.toolCalls.push({ name: toolName, args });
    if (endpointByToolName.has(toolName)) {
      const endpointId = endpointByToolName.get(toolName);
      state.selectedEndpoint = endpointId;
      const result = simulatedRun(endpointId);
      state.lastResult = result;
      return { result, selection: endpointId };
    }
    if (toolName === 'discover') {
      const page = discoverCatalog(catalog, {
        query: args.query,
        provider: args.provider,
        limit: args.limit,
      });
      state.lastResult = page;
      return { result: page };
    }
    if (toolName === 'inspect') {
      const body = inspectEndpoint(catalog, args.endpoint);
      const result = body || { error: { code: 'endpoint_not_found', message: 'not found' } };
      state.lastResult = result;
      return { result };
    }
    if (/^run(_read|_write)?$/.test(toolName)) {
      const ep = resolveEndpoint(catalog, args.endpoint);
      const endpointId = ep ? ep.id : String(args.endpoint ?? '');
      state.selectedEndpoint = endpointId || null;
      const result = simulatedRun(endpointId);
      state.lastResult = result;
      return { result, selection: endpointId || null };
    }
    const result = { error: { code: 'unknown_tool', message: `unknown tool ${toolName}` } };
    state.lastResult = result;
    return { result };
  };
  return { state, endpointByToolName, execute };
}

function createMockPolicy(arm, catalog, task) {
  let step = 0;
  const findConcrete = (endpointId) =>
    arm.tools.find((tool) => tool.kind === 'endpoint' && tool.endpointId === endpointId);
  return {
    next(ctx) {
      if (arm.name === 'meta3') {
        if (step === 0) {
          step += 1;
          return { name: 'discover', args: { query: task.prompt, limit: 10 } };
        }
        if (step === 1) {
          step += 1;
          const top = ctx.state.lastResult?.items?.[0];
          if (!top) return null;
          return { name: 'inspect', args: { endpoint: top.id } };
        }
        if (step === 2) {
          step += 1;
          const topId = ctx.state.lastResult?.id;
          if (!topId) return null;
          return { name: 'run', args: { endpoint: topId, input: {} } };
        }
        return null;
      }
      if (arm.name === 'concrete40') {
        if (step === 0) {
          step += 1;
          const page = discoverCatalog(catalog, { query: task.prompt, limit: 1 });
          const top = page.items[0];
          if (!top) return null;
          const concrete = findConcrete(top.id);
          if (concrete) return { name: concrete.name, args: {} };
          if (arm.fallbackTools.includes('discover')) {
            return { name: 'discover', args: { query: task.prompt, limit: 10 } };
          }
          return null;
        }
        if (step === 1) {
          step += 1;
          const top = ctx.state.lastResult?.items?.[0];
          if (!top) return null;
          const concrete = findConcrete(top.id);
          if (concrete) return { name: concrete.name, args: {} };
          const runName = arm.fallbackTools.find((name) => /^run(_read|_write)?$/.test(name));
          if (runName) return { name: runName, args: { endpoint: top.id, input: {} } };
          return null;
        }
        return null;
      }
      if (step > 0) return null;
      step += 1;
      const page = discoverCatalog(catalog, { query: task.prompt, limit: 1 });
      const top = page.items[0];
      if (top) {
        const tool = findConcrete(top.id);
        if (tool) return { name: tool.name, args: {} };
      }
      let best = null;
      for (const tool of arm.tools) {
        if (tool.kind !== 'endpoint') continue;
        const ep = catalog.byId.get(tool.endpointId);
        if (!ep) continue;
        const scored = scoreEndpoint(ep, task.prompt);
        if (!best || scored.score > best.score) best = { tool, score: scored.score };
      }
      if (best && best.score > 0) return { name: best.tool.name, args: {} };
      return null;
    },
  };
}

async function runMockTask({ task, arm, catalog, options, toolTokens }) {
  const ctx = createToolContext(catalog, arm, task);
  const policy = createMockPolicy(arm, catalog, task);
  const system = systemPrompt(arm);
  const history = [{ role: 'user', content: task.prompt }];
  let turns = 0;
  let error = null;
  let inputTokens = 0;
  let outputTokens = 0;
  try {
    while (turns < (options.maxTurns ?? 6)) {
      const call = policy.next(ctx);
      if (!call) break;
      const turnInput = Math.ceil(
        (system.length + toolTokens.fullBytes + JSON.stringify(history).length) / 4,
      );
      const output = ctx.execute(call.name, call.args);
      const turnOutput = estimateTokens(JSON.stringify(call));
      inputTokens += turnInput;
      outputTokens += turnOutput;
      history.push({ role: 'assistant', content: JSON.stringify(call) });
      history.push({
        role: 'tool',
        name: call.name,
        content: JSON.stringify(output.result ?? output),
      });
      turns += 1;
      if (output.selection) break;
    }
  } catch (err) {
    error = err instanceof Error ? err.message : String(err);
  }
  const selectedEndpoint = ctx.state.selectedEndpoint;
  return {
    taskId: task.id,
    expectedEndpoint: task.expected_endpoint,
    selectedEndpoint,
    correct: selectedEndpoint === task.expected_endpoint,
    turns,
    toolCalls: ctx.state.toolCalls,
    usage: {
      inputTokens,
      outputTokens,
      totalTokens: inputTokens + outputTokens,
      estimated: true,
    },
    error,
  };
}

function normalizeOpenAIUsage(usage = {}) {
  const inputTokens = usage.input_tokens || 0;
  const outputTokens = usage.output_tokens || 0;
  return {
    inputTokens,
    outputTokens,
    totalTokens: usage.total_tokens ?? inputTokens + outputTokens,
    raw: usage,
  };
}

function normalizeAnthropicUsage(usage = {}) {
  const cacheRead = usage.cache_read_input_tokens || 0;
  const cacheCreation = usage.cache_creation_input_tokens || 0;
  const inputTokens = (usage.input_tokens || 0) + cacheRead + cacheCreation;
  const outputTokens = usage.output_tokens || 0;
  return {
    inputTokens,
    outputTokens,
    totalTokens: inputTokens + outputTokens,
    cacheCreationInputTokens: cacheCreation,
    cacheReadInputTokens: cacheRead,
    raw: usage,
  };
}

function addUsage(target, usage) {
  target.inputTokens += usage.inputTokens || 0;
  target.outputTokens += usage.outputTokens || 0;
  target.totalTokens += usage.totalTokens || 0;
  if (usage.cacheReadInputTokens) {
    target.cacheReadInputTokens = (target.cacheReadInputTokens || 0) + usage.cacheReadInputTokens;
  }
  if (usage.cacheCreationInputTokens) {
    target.cacheCreationInputTokens =
      (target.cacheCreationInputTokens || 0) + usage.cacheCreationInputTokens;
  }
}

async function runOpenAITask({ task, arm, catalog, options, tools }) {
  const ctx = createToolContext(catalog, arm, task);
  const apiKey = process.env.OPENAI_API_KEY;
  if (!apiKey) throw new Error('OPENAI_API_KEY is not set');
  const endpoint = process.env.OPENAI_BASE_URL || 'https://api.openai.com/v1/responses';
  const input = [{ role: 'user', content: task.prompt }];
  const usage = { inputTokens: 0, outputTokens: 0, totalTokens: 0 };
  let turns = 0;
  let error = null;
  try {
    while (turns < (options.maxTurns ?? 6)) {
      const response = await fetch(endpoint, {
        method: 'POST',
        headers: {
          authorization: `Bearer ${apiKey}`,
          'content-type': 'application/json',
        },
        body: JSON.stringify({
          model: options.model,
          instructions: systemPrompt(arm),
          input,
          tools,
          parallel_tool_calls: false,
          max_output_tokens: options.maxOutputTokens ?? 1024,
        }),
      });
      const text = await response.text();
      if (!response.ok) throw new Error(`OpenAI ${response.status}: ${text.slice(0, 500)}`);
      const body = JSON.parse(text);
      addUsage(usage, normalizeOpenAIUsage(body.usage));
      const outputItems = Array.isArray(body.output) ? body.output : [];
      for (const item of outputItems) input.push(item);
      turns += 1;
      const calls = outputItems.filter((item) => item.type === 'function_call');
      if (calls.length === 0) break;
      for (const call of calls) {
        const args = (() => {
          try {
            return JSON.parse(call.arguments || '{}');
          } catch {
            return {};
          }
        })();
        const result = ctx.execute(resolveToolCallName(arm, call.name), args);
        input.push({
          type: 'function_call_output',
          call_id: call.call_id,
          output: JSON.stringify(result.result ?? result),
        });
      }
      if (ctx.state.selectedEndpoint) break;
    }
  } catch (err) {
    error = err instanceof Error ? err.message : String(err);
  }
  return {
    taskId: task.id,
    expectedEndpoint: task.expected_endpoint,
    selectedEndpoint: ctx.state.selectedEndpoint,
    correct: ctx.state.selectedEndpoint === task.expected_endpoint,
    turns,
    toolCalls: ctx.state.toolCalls,
    usage,
    error,
  };
}

async function runAnthropicTask({ task, arm, catalog, options, tools }) {
  const ctx = createToolContext(catalog, arm, task);
  const apiKey = process.env.ANTHROPIC_API_KEY;
  if (!apiKey) throw new Error('ANTHROPIC_API_KEY is not set');
  const endpoint = process.env.ANTHROPIC_BASE_URL || 'https://api.anthropic.com/v1/messages';
  const messages = [{ role: 'user', content: task.prompt }];
  const usage = { inputTokens: 0, outputTokens: 0, totalTokens: 0 };
  let turns = 0;
  let error = null;
  try {
    while (turns < (options.maxTurns ?? 6)) {
      const response = await fetch(endpoint, {
        method: 'POST',
        headers: {
          'x-api-key': apiKey,
          'anthropic-version': process.env.ANTHROPIC_VERSION || '2026-10-21',
          'content-type': 'application/json',
        },
        body: JSON.stringify({
          model: options.model,
          max_tokens: options.maxOutputTokens ?? 1024,
          system: systemPrompt(arm),
          messages,
          tools,
        }),
      });
      const text = await response.text();
      if (!response.ok) throw new Error(`Anthropic ${response.status}: ${text.slice(0, 500)}`);
      const body = JSON.parse(text);
      addUsage(usage, normalizeAnthropicUsage(body.usage));
      const content = Array.isArray(body.content) ? body.content : [];
      messages.push({ role: 'assistant', content });
      turns += 1;
      const toolUses = content.filter((block) => block.type === 'tool_use');
      if (toolUses.length === 0) {
        if (body.stop_reason === 'pause_turn') continue;
        break;
      }
      const results = [];
      for (const use of toolUses) {
        const result = ctx.execute(use.name, use.input || {});
        results.push({
          type: 'tool_result',
          tool_use_id: use.id,
          content: JSON.stringify(result.result ?? result),
        });
      }
      messages.push({ role: 'user', content: results });
      if (ctx.state.selectedEndpoint) break;
    }
  } catch (err) {
    error = err instanceof Error ? err.message : String(err);
  }
  return {
    taskId: task.id,
    expectedEndpoint: task.expected_endpoint,
    selectedEndpoint: ctx.state.selectedEndpoint,
    correct: ctx.state.selectedEndpoint === task.expected_endpoint,
    turns,
    toolCalls: ctx.state.toolCalls,
    usage,
    error,
  };
}

// ---------------------------------------------------------------------------
// Evaluation, reporting and CLI

export async function loadCatalogFromFile(path = DEFAULT_CATALOG_PATH) {
  const raw = JSON.parse(await readFile(resolve(path), 'utf8'));
  return normalizeCatalog(raw, { source: resolve(path) });
}

export async function loadCatalogFromUrl(url) {
  const items = [];
  let offset = 0;
  const limit = 200;
  let total = null;
  while (true) {
    const pageUrl = new URL(url);
    pageUrl.searchParams.set('limit', String(limit));
    pageUrl.searchParams.set('offset', String(offset));
    const response = await fetch(pageUrl);
    if (!response.ok) {
      throw new Error(`catalog fetch failed: ${response.status} ${response.statusText}`);
    }
    const page = await response.json();
    const rows = Array.isArray(page.items)
      ? page.items
      : Array.isArray(page.endpoints)
        ? page.endpoints
        : [];
    items.push(...rows);
    if (typeof page.total === 'number') total = page.total;
    offset += rows.length;
    if (rows.length === 0 || (total !== null && offset >= total)) break;
  }
  return normalizeCatalog({ endpoints: items }, { source: url });
}

export async function loadTasksFile(path = DEFAULT_TASKS_PATH) {
  const raw = JSON.parse(await readFile(resolve(path), 'utf8'));
  const tasks = Array.isArray(raw) ? raw : raw.tasks;
  if (!Array.isArray(tasks)) throw new Error('tasks file must be an array or {tasks:[...]}');
  const seen = new Set();
  return tasks.map((task, index) => {
    if (!task || typeof task !== 'object') throw new Error(`task ${index} is not an object`);
    const id = String(task.id || `t${index + 1}`);
    if (seen.has(id)) throw new Error(`duplicate task id ${id}`);
    seen.add(id);
    if (typeof task.prompt !== 'string' || !task.prompt.trim()) {
      throw new Error(`task ${id} has no prompt`);
    }
    if (typeof task.expected_endpoint !== 'string' || !task.expected_endpoint.trim()) {
      throw new Error(`task ${id} has no expected_endpoint`);
    }
    return { ...task, id };
  });
}

export async function loadTrafficFile(path) {
  if (!path) return {};
  const raw = JSON.parse(await readFile(resolve(path), 'utf8'));
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
    throw new Error('traffic file must be a JSON object of endpoint id -> number');
  }
  return raw;
}

function sumUsage(list) {
  return list.reduce(
    (acc, item) => {
      acc.inputTokens += item.usage?.inputTokens || 0;
      acc.outputTokens += item.usage?.outputTokens || 0;
      acc.totalTokens += item.usage?.totalTokens || 0;
      return acc;
    },
    { inputTokens: 0, outputTokens: 0, totalTokens: 0 },
  );
}

function round(value, digits = 2) {
  const factor = 10 ** digits;
  return Math.round(value * factor) / factor;
}

function summarize(results, toolTokens) {
  const count = results.length;
  const correct = results.filter((r) => r.correct).length;
  const errors = results.filter((r) => r.error).length;
  const usage = sumUsage(results);
  const turns = results.reduce((sum, r) => sum + (r.turns || 0), 0);
  const calls = results.reduce((sum, r) => sum + (r.toolCalls?.length || 0), 0);
  return {
    runs: count,
    correct,
    accuracy: count ? round(correct / count, 4) : 0,
    errors,
    avgInputTokens: count ? round(usage.inputTokens / count) : 0,
    avgOutputTokens: count ? round(usage.outputTokens / count) : 0,
    avgTotalTokens: count ? round(usage.totalTokens / count) : 0,
    avgTurns: count ? round(turns / count) : 0,
    avgToolCalls: count ? round(calls / count) : 0,
    definitionTokens: toolTokens.fullTokens,
    initialDefinitionTokens: toolTokens.initialTokens,
  };
}

export async function evaluate({
  catalog,
  tasks,
  provider = 'mock',
  model = null,
  arms = ARM_NAMES,
  runs = 1,
  options = {},
}) {
  if (!['mock', 'openai', 'anthropic'].includes(provider)) {
    throw new Error(`unknown provider "${provider}"; expected mock, openai or anthropic`);
  }
  if (provider === 'openai' && !process.env.OPENAI_API_KEY) {
    throw new Error('OPENAI_API_KEY is required for --provider openai');
  }
  if (provider === 'anthropic' && !process.env.ANTHROPIC_API_KEY) {
    throw new Error('ANTHROPIC_API_KEY is required for --provider anthropic');
  }
  const selectedModel =
    model ||
    (provider === 'openai'
      ? 'gpt-5.4'
      : provider === 'anthropic'
        ? 'claude-sonnet-4-6'
        : 'mock-deterministic');
  const usable = [];
  const skipped = [];
  for (const task of tasks) {
    const ep = resolveEndpoint(catalog, task.expected_endpoint);
    if (ep) usable.push({ ...task, expected_endpoint: ep.id });
    else skipped.push({ id: task.id, expected_endpoint: task.expected_endpoint });
  }
  if (usable.length === 0) {
    throw new Error('no task expected_endpoint resolved in the catalog');
  }
  const report = {
    harness: 'eval-tool-surface',
    version: 1,
    generated_at: new Date().toISOString(),
    provider,
    model: selectedModel,
    runs,
    top: options.top ?? 40,
    tasks_loaded: tasks.length,
    tasks_evaluated: usable.length,
    skipped_tasks: skipped,
    catalog: {
      source: catalog.source,
      endpoints: catalog.endpoints.length,
      providers: catalog.providers.length,
      free: catalog.endpoints.filter((ep) => ep.free).length,
      kinds: catalog.endpoints.reduce((acc, ep) => {
        acc[ep.kind] = (acc[ep.kind] || 0) + 1;
        return acc;
      }, {}),
    },
    selectionHeuristic: SELECTION_HEURISTIC,
    measurement: {
      kind: provider === 'mock' ? 'deterministic-self-test' : 'vendor-tool-selection',
      real_vendor_measurement: provider !== 'mock',
      note:
        provider === 'mock'
          ? 'Deterministic offline self-test only; no LLM or vendor API was called. Do not cite these numbers as vendor tool-search results.'
          : 'Live vendor tool-selection measurement via the provider API; verify request-shape compatibility with the selected model.',
    },
    notes: [
      provider === 'mock'
        ? 'mock provider: deterministic offline lexical policy simulating the agent loop; token counts are estimates, not real LLM measurements.'
        : `${provider}: token usage comes from provider responses; tool definition estimates are deterministic chars/4 estimates.`,
      'Upstream runs are simulated locally: the harness measures tool/endpoint selection, not data execution.',
      'Real vendor measurement (openai/anthropic) is owner-run and pending API credentials; no vendor accuracy or token numbers are checked into the repo.',
    ],
    arms: {},
    summary: [],
  };
  for (const armName of arms) {
    const arm = buildArm(armName, catalog, {
      top: options.top ?? 40,
      traffic: options.traffic || {},
      allLimit: options.allLimit,
      metaTools: options.metaTools,
      fallbackTools: options.fallbackTools,
    });
    const toolTokens = estimateArmToolTokens(arm, {
      provider,
      catalog,
      options,
    });
    let encodedTools = null;
    if (provider === 'openai') {
      encodedTools = encodeOpenAITools(arm, catalog, options);
    } else if (provider === 'anthropic') {
      encodedTools = encodeAnthropicTools(arm, options);
    }
    const results = [];
    for (const task of usable) {
      for (let run = 0; run < runs; run += 1) {
        let result;
        if (provider === 'mock') {
          result = await runMockTask({ task, arm, catalog, options, toolTokens });
        } else if (provider === 'openai') {
          result = await runOpenAITask({
            task,
            arm,
            catalog,
            options: { ...options, model: selectedModel },
            tools: encodedTools,
            toolTokens,
          });
        } else {
          result = await runAnthropicTask({
            task,
            arm,
            catalog,
            options: { ...options, model: selectedModel },
            tools: encodedTools,
            toolTokens,
          });
        }
        results.push({ ...result, run: run + 1 });
      }
    }
    const summary = summarize(results, toolTokens);
    report.arms[armName] = {
      toolCount: arm.toolCount,
      concreteToolCount: arm.concreteToolCount,
      fallbackTools: arm.fallbackTools,
      deferredToolCount: arm.deferredToolCount,
      topEndpoints: arm.topEndpointIds,
      definitionTokens: toolTokens,
      summary,
      results,
    };
    report.summary.push({ provider, model: selectedModel, arm: armName, ...summary });
  }
  for (const row of report.summary) {
    row.toolCount = report.arms[row.arm].toolCount;
    row.concreteToolCount = report.arms[row.arm].concreteToolCount;
  }
  return report;
}

export function riskNotesForProvider(provider) {
  if (provider === 'mock') {
    return [
      'Mock output validates harness mechanics only. Do not cite mock accuracy/token numbers as vendor tool-search evidence.',
    ];
  }
  return [
    'Requires paid vendor credentials and has not been measured in CI; tool-search request shapes are documented as owner-verified.',
  ];
}

function summaryTable(report) {
  const lines = [];
  lines.push(
    `provider=${report.provider} model=${report.model} tasks=${report.tasks_evaluated}/${report.tasks_loaded} runs=${report.runs}`,
  );
  const header = [
    'arm',
    'tools',
    'accuracy',
    'avgIn',
    'avgOut',
    'avgTotal',
    'defFull',
    'defInit',
    'errors',
  ];
  const rows = report.summary.map((row) => [
    row.arm,
    String(row.toolCount),
    `${(row.accuracy * 100).toFixed(1)}%`,
    String(row.avgInputTokens),
    String(row.avgOutputTokens),
    String(row.avgTotalTokens),
    String(row.definitionTokens),
    String(row.initialDefinitionTokens),
    String(row.errors),
  ]);
  const widths = header.map((h, i) =>
    Math.max(h.length, ...rows.map((r) => r[i].length)),
  );
  const fmt = (cols) => cols.map((c, i) => c.padEnd(widths[i])).join('  ');
  lines.push(fmt(header));
  for (const row of rows) lines.push(fmt(row));
  return lines.join('\n');
}

function parseList(value) {
  return String(value)
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);
}

export function parseArgs(argv = process.argv.slice(2)) {
  const options = {
    provider: 'mock',
    arms: 'meta3,concrete40,all',
    tasks: DEFAULT_TASKS_PATH,
    catalog: DEFAULT_CATALOG_PATH,
    catalogUrl: null,
    top: 40,
    runs: 1,
    model: null,
    out: null,
    traffic: null,
    allLimit: 0,
    metaTools: DEFAULT_META_TOOLS.join(','),
    fallbackTools: DEFAULT_FALLBACK_TOOLS.join(','),
    toolSearch: 'auto',
    openaiShape: 'namespace',
    anthropicToolSearch: 'bm25',
    maxTurns: 6,
    maxOutputTokens: 1024,
    selfTest: false,
    help: false,
  };
  const valueFlags = {
    provider: 'provider',
    arms: 'arms',
    tasks: 'tasks',
    catalog: 'catalog',
    'catalog-url': 'catalogUrl',
    top: 'top',
    runs: 'runs',
    model: 'model',
    out: 'out',
    traffic: 'traffic',
    'all-limit': 'allLimit',
    'meta-tools': 'metaTools',
    'fallback-tools': 'fallbackTools',
    'tool-search': 'toolSearch',
    'openai-shape': 'openaiShape',
    'anthropic-tool-search': 'anthropicToolSearch',
    'max-turns': 'maxTurns',
    'max-output-tokens': 'maxOutputTokens',
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--self-test') {
      options.selfTest = true;
      continue;
    }
    if (arg === '--help' || arg === '-h') {
      options.help = true;
      continue;
    }
    if (!arg.startsWith('--')) throw new Error(`unexpected argument ${arg}`);
    const eq = arg.indexOf('=');
    const key = eq >= 0 ? arg.slice(2, eq) : arg.slice(2);
    const inline = eq >= 0 ? arg.slice(eq + 1) : null;
    if (!(key in valueFlags)) throw new Error(`unknown option --${key}`);
    const value = inline !== null ? inline : argv[++i];
    if (value === undefined) throw new Error(`option --${key} needs a value`);
    const field = valueFlags[key];
    if (['top', 'runs', 'allLimit', 'maxTurns', 'maxOutputTokens'].includes(field)) {
      const parsed = Number(value);
      if (!Number.isInteger(parsed) || parsed < 0) {
        throw new Error(`--${key} must be a non-negative integer`);
      }
      options[field] = parsed;
    } else {
      options[field] = value;
    }
  }
  if (!['auto', 'on', 'off'].includes(options.toolSearch)) {
    throw new Error('--tool-search must be auto, on or off');
  }
  if (!['namespace', 'function'].includes(options.openaiShape)) {
    throw new Error('--openai-shape must be namespace or function');
  }
  if (!['bm25', 'regex'].includes(options.anthropicToolSearch)) {
    throw new Error('--anthropic-tool-search must be bm25 or regex');
  }
  return options;
}

function helpText() {
  return `Usage: node scripts/eval-tool-surface.mjs [options]

Options:
  --provider mock|openai|anthropic   Provider adapter (default: mock, offline)
  --arms meta3,concrete40,all        Arms to evaluate (default: all three)
  --tasks <file>                     Task JSON (default: scripts/eval-tool-surface.tasks.json)
  --catalog <file>                   Catalog JSON (default: scripts/eval-tool-surface.catalog.json)
  --catalog-url <url>                Load live catalog via public endpoints pagination
  --top <n>                          Concrete arm endpoint count (default: 40)
  --traffic <file>                   Optional JSON object: endpoint id -> traffic weight
  --all-limit <n>                    Cap the all-tools arm (0 = no cap, default: 0)
  --meta-tools <csv>                 Meta tools for meta3 (default: discover,inspect,run)
  --fallback-tools <csv>             Fallback meta tools for concrete40 (default: discover,inspect,run)
  --runs <n>                         Runs per task (default: 1)
  --model <name>                     Provider model (defaults per provider)
  --tool-search auto|on|off          Vendor tool search toggle (default: auto)
  --openai-shape namespace|function  OpenAI tool encoding (default: namespace)
  --anthropic-tool-search bm25|regex Anthropic tool search variant (default: bm25)
  --max-turns <n>                    Agent loop turn cap (default: 6)
  --max-output-tokens <n>            Provider max output tokens (default: 1024)
  --out <file>                       Write the JSON report to a file
  --self-test                        Run hermetic deterministic self-checks
  --help                             Show this help

Environment: OPENAI_API_KEY, ANTHROPIC_API_KEY (real runs only), optional
OPENAI_BASE_URL, ANTHROPIC_BASE_URL, ANTHROPIC_VERSION.
Report JSON goes to stdout (and --out); the summary table goes to stderr.`;
}

async function selfTest() {
  const assert = (condition, message) => {
    if (!condition) throw new Error(`self-test failed: ${message}`);
  };
  const catalog = await loadCatalogFromFile();
  const tasks = await loadTasksFile();
  assert(catalog.endpoints.length > 150, 'fixture catalog is too small');
  assert(tasks.length >= 90 && tasks.length <= 110, `expected ~100 tasks, got ${tasks.length}`);
  for (const task of tasks) {
    assert(
      resolveEndpoint(catalog, task.expected_endpoint),
      `task ${task.id} expected endpoint missing: ${task.expected_endpoint}`,
    );
  }
  const kinds = new Set(
    tasks.map((task) => resolveEndpoint(catalog, task.expected_endpoint).kind),
  );
  assert(
    kinds.has('hosted') && kinds.has('native') && kinds.has('http'),
    'tasks must span hosted/native/http (connector) catalog entries',
  );

  const meta = buildArm('meta3', catalog, {});
  assert(meta.toolCount === 3, 'meta3 must expose 3 tools');
  const concrete = buildArm('concrete40', catalog, { top: 40 });
  assert(concrete.concreteToolCount === 40, 'concrete40 must expose 40 concrete tools');
  assert(
    concrete.toolCount === 40 + concrete.fallbackTools.length,
    'concrete40 count must be 40 + fallback',
  );
  const all = buildArm('all', catalog, {});
  assert(all.toolCount === catalog.endpoints.length, 'all arm must expose whole catalog');

  const top1 = selectTopEndpoints(catalog.endpoints, { top: 40 });
  const top2 = selectTopEndpoints(catalog.endpoints, { top: 40 });
  assert(top1.length === 40, 'top selection length');
  assert(
    top1.map((ep) => ep.id).join(',') === top2.map((ep) => ep.id).join(','),
    'top selection deterministic',
  );
  assert(top1.every((ep) => ep.free), 'top selection must prefer free endpoints');
  assert(new Set(top1.map((ep) => ep.provider)).size === 40, 'top selection provider diversity');
  const weighted = selectTopEndpoints(catalog.endpoints, {
    top: 40,
    traffic: { 'nasdaq--get_stock_quote': 1000 },
  });
  assert(
    weighted[0].id === 'nasdaq--get_stock_quote',
    'traffic weights must rank weighted endpoint first',
  );

  assert(estimateTokens('abcd') === 1, 'token estimator ceil');
  assert(estimateTokens('abcdefgh') === 2, 'token estimator monotonic');
  const metaTokens = estimateArmToolTokens(meta, { provider: 'anthropic', catalog });
  const concreteTokens = estimateArmToolTokens(concrete, {
    provider: 'anthropic',
    catalog,
    options: {},
  });
  const allTokens = estimateArmToolTokens(all, { provider: 'anthropic', catalog });
  assert(metaTokens.fullTokens < concreteTokens.fullTokens, 'meta tokens < concrete tokens');
  assert(concreteTokens.fullTokens < allTokens.fullTokens, 'concrete tokens < all tokens');
  assert(
    concreteTokens.initialTokens < concreteTokens.fullTokens,
    'anthropic deferred tools must not count as initial context',
  );
  const openaiOff = encodeOpenAITools(concrete, catalog, { toolSearch: 'off' });
  assert(
    !openaiOff.some((tool) => tool.type === 'tool_search'),
    'tool-search off must not add the search tool',
  );
  const openaiOffFns = openaiOff.flatMap((tool) =>
    tool.type === 'namespace' ? tool.tools : tool.type === 'function' ? [tool] : [],
  );
  assert(
    openaiOffFns.length === concrete.toolCount,
    'tool-search off must expose every canonical tool',
  );
  assert(
    openaiOffFns.every((fn) => !fn.defer_loading),
    'tool-search off must not defer tools',
  );
  const openaiOn = encodeOpenAITools(concrete, catalog, { toolSearch: 'on' });
  assert(
    openaiOn.some((tool) => tool.type === 'tool_search'),
    'tool-search on must add the search tool',
  );
  const anthropicOff = encodeAnthropicTools(concrete, { toolSearch: 'off' });
  assert(
    anthropicOff.length === concrete.toolCount && anthropicOff.every((t) => !t.defer_loading),
    'anthropic tool-search off must expose non-deferred tools',
  );

  const report1 = await evaluate({
    catalog,
    tasks: tasks.slice(0, 5),
    provider: 'mock',
    arms: ['meta3', 'concrete40', 'all'],
    runs: 1,
    options: {},
  });
  const report2 = await evaluate({
    catalog,
    tasks: tasks.slice(0, 5),
    provider: 'mock',
    arms: ['meta3', 'concrete40', 'all'],
    runs: 1,
    options: {},
  });
  assert(report1.summary.length === 3, 'mock report summary rows');
  for (const row of report1.summary) {
    assert(typeof row.accuracy === 'number', `accuracy numeric for ${row.arm}`);
    assert(typeof row.avgTotalTokens === 'number', `tokens numeric for ${row.arm}`);
    assert(row.runs === 5, `mock runs count for ${row.arm}`);
  }
  assert(
    JSON.stringify(report1.summary) === JSON.stringify(report2.summary),
    'mock evaluation deterministic',
  );
  JSON.stringify(report1);
  console.log('self-test ok');
}

async function main() {
  const options = parseArgs();
  if (options.help) {
    console.log(helpText());
    return;
  }
  if (options.selfTest) {
    await selfTest();
    return;
  }
  const catalog = options.catalogUrl
    ? await loadCatalogFromUrl(options.catalogUrl)
    : await loadCatalogFromFile(options.catalog);
  const tasks = await loadTasksFile(options.tasks);
  const traffic = await loadTrafficFile(options.traffic);
  const arms = parseList(options.arms);
  for (const arm of arms) {
    if (!ARM_NAMES.includes(arm)) throw new Error(`unknown arm "${arm}"`);
  }
  const report = await evaluate({
    catalog,
    tasks,
    provider: options.provider,
    model: options.model,
    arms,
    runs: Math.max(1, options.runs || 1),
    options: {
      top: options.top,
      traffic,
      allLimit: options.allLimit,
      metaTools: parseList(options.metaTools),
      fallbackTools: parseList(options.fallbackTools),
      toolSearch: options.toolSearch,
      openaiShape: options.openaiShape,
      anthropicToolSearch: options.anthropicToolSearch,
      maxTurns: options.maxTurns,
      maxOutputTokens: options.maxOutputTokens,
    },
  });
  report.risks = riskNotesForProvider(options.provider);
  const json = `${JSON.stringify(report, null, 2)}\n`;
  if (options.out) {
    await writeFile(resolve(options.out), json);
  }
  console.error(summaryTable(report));
  process.stdout.write(json);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main().catch((err) => {
    console.error(`eval-tool-surface: ${err instanceof Error ? err.message : err}`);
    process.exit(1);
  });
}
