// Builds registry/registry.json, deploy/servers.json and the Rust test fixture
// from each server's handler.mjs. Deterministic: sorted, fixed timestamp.
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const GENERATED_AT = '2026-12-15T00:00:00.000Z';
const SERVER_DIRS = [
  'aaa-gas-prices',
  'artificial-analysis',
  'carfax',
  'edmunds',
  'finviz',
  'idealist',
  'iqair',
  'nasdaq',
  'secform4',
  'the-companies-api',
  'weather-underground',
  'web3.career',
  'yahoo-finance',
  'ycombinator',
];
const PROVIDER_ALIASES = { 'yahoo-finance-free': 'yahoo-finance' };
const BACKENDS = { 'web3.career': 'web3-career' };

const fail = (message) => {
  throw new Error(`build-registry: ${message}`);
};
const canonicalProvider = (id) => PROVIDER_ALIASES[id] ?? id;
const providerSlug = (id) => canonicalProvider(id).toLowerCase().replace(/[^a-z0-9]+/g, '_');
const backendFor = (id) => BACKENDS[canonicalProvider(id)] ?? canonicalProvider(id);
const canonicalId = (repoId, providerId) => {
  const at = repoId.indexOf('--');
  if (at < 0) fail(`endpoint id has no "--": ${repoId}`);
  const operation = repoId
    .slice(at + 2)
    .replace(/^~/, '')
    .toLowerCase()
    .replace(/-/g, '_');
  return `${providerSlug(providerId)}--${operation}`;
};

const listFromLine = (value) => [
  ...new Set(
    value
      .split(',')
      .map((item) => item.trim().toLowerCase())
      .filter(Boolean),
  ),
];

// Reads `- keywords: ...` and `- aliases: ...` from `## Agent metadata`.
const agentMetadata = (brief) => {
  const metadata = { keywords: [], aliases: [] };
  const afterHeading = brief.split(/^##\s+Agent metadata\s*$/m)[1];
  if (!afterHeading) return metadata;
  const section = afterHeading.split(/^##\s+/m)[0];
  for (const key of ['keywords', 'aliases']) {
    const match = section.match(new RegExp(`^\\s*-\\s*${key}\\s*:\\s*(.*)$`, 'im'));
    if (match) metadata[key] = listFromLine(match[1]);
  }
  return metadata;
};

const readAgentMetadata = async (dir) => {
  try {
    return agentMetadata(await readFile(join(ROOT, 'servers', dir, 'BRIEF.md'), 'utf8'));
  } catch (error) {
    if (error.code === 'ENOENT') return { keywords: [], aliases: [] };
    throw error;
  }
};

const providers = [];
const endpoints = [];
const servers = {};

for (const dir of SERVER_DIRS) {
  const mod = await import(pathToFileURL(join(ROOT, 'servers', dir, 'handler.mjs')).href);
  const { PROVIDER, ENDPOINTS } = mod;
  if (!PROVIDER || !Array.isArray(ENDPOINTS)) fail(`servers/${dir}/handler.mjs missing PROVIDER/ENDPOINTS`);

  const providerId = canonicalProvider(PROVIDER.id);
  const backend = backendFor(PROVIDER.id);
  const metadata = await readAgentMetadata(dir);
  servers[backend] = `http://${backend}:8080`;
  providers.push({
    id: providerId,
    name: PROVIDER.name,
    description: PROVIDER.description,
    url: PROVIDER.url,
    docs_url: PROVIDER.docs_url,
  });

  for (const row of ENDPOINTS) {
    if (row.provider !== PROVIDER.id) fail(`${row.id}: provider ${row.provider} !== ${PROVIDER.id}`);
    const id = canonicalId(row.id, PROVIDER.id);
    endpoints.push({
      id,
      provider: providerId,
      backend,
      repo_id: row.id,
      name: row.name,
      description: row.description,
      category: row.category,
      tags: row.tags,
      keywords: metadata.keywords,
      aliases: metadata.aliases,
      price_micros: row.price_micros,
      input_schema: row.input,
    });
  }
}

providers.sort((a, b) => a.id.localeCompare(b.id));
endpoints.sort((a, b) => a.id.localeCompare(b.id));

const providerIds = new Set(providers.map((p) => p.id));
if (providerIds.size !== providers.length) fail('duplicate provider ids');
if (providers.length !== SERVER_DIRS.length) fail(`expected ${SERVER_DIRS.length} providers, got ${providers.length}`);
if (endpoints.length !== 122) fail(`expected 122 endpoints, got ${endpoints.length}`);

const canonicalIds = new Set();
const repoIds = new Set();
const counts = new Map();
for (const ep of endpoints) {
  if (canonicalIds.has(ep.id)) fail(`duplicate canonical id: ${ep.id}`);
  if (repoIds.has(ep.repo_id)) fail(`duplicate repo_id: ${ep.repo_id}`);
  canonicalIds.add(ep.id);
  repoIds.add(ep.repo_id);
  if (!providerIds.has(ep.provider)) fail(`${ep.id}: unknown provider ${ep.provider}`);
  if (!(ep.backend in servers)) fail(`${ep.id}: unknown backend ${ep.backend}`);
  counts.set(ep.provider, (counts.get(ep.provider) ?? 0) + 1);
}

const expected = [
  'nasdaq--get_stock_quote',
  'aaa_gas_prices--get_national_average',
  'web3_career--get_company_jobs',
  'ycombinator--get_company',
  'yahoo_finance--get_quote',
];
for (const id of expected) {
  if (!canonicalIds.has(id)) fail(`missing expected canonical id: ${id}`);
}

// The native backend serves its endpoints from Node's live catalog, so it is
// added to servers.json only; the hosted registry stays at 122 endpoints.
servers['openoid-native'] = 'http://openoid-native:8080';

const json = (value) => `${JSON.stringify(value, null, 2)}\n`;
const registry = { generated_at: GENERATED_AT, providers, endpoints };
const sortedServers = Object.fromEntries(Object.entries(servers).sort(([a], [b]) => a.localeCompare(b)));

await mkdir(join(ROOT, 'registry'), { recursive: true });
await writeFile(join(ROOT, 'registry', 'registry.json'), json(registry));
await writeFile(join(ROOT, 'deploy', 'servers.json'), json(sortedServers));
await mkdir(join(ROOT, 'gateway', 'tests', 'fixtures'), { recursive: true });
await writeFile(join(ROOT, 'gateway', 'tests', 'fixtures', 'registry.json'), json(registry));

console.log(`endpoints: ${endpoints.length}`);
for (const p of providers) console.log(`${p.id}: ${counts.get(p.id) ?? 0}`);
