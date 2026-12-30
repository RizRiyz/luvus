import path from "node:path";
import { fileURLToPath } from "node:url";

export interface BridgeConfig {
  host: "127.0.0.1";
  port: number;
  luvusBin: string;
  luvusHome?: string;
  session?: string;
  control: boolean;
  origins: ReadonlySet<string>;
  appDir: string;
  browserTicketSeconds: number | undefined;
  browserMaxDevices: number;
  publicUrl?: string;
}

export function loadConfig(env: NodeJS.ProcessEnv = process.env): BridgeConfig {
  const port = boundedInteger(env.LUVUS_WEB_PORT, 4174, 0, 65_535, "LUVUS_WEB_PORT");
  const browserTicketSeconds = env.LUVUS_WEB_TICKET_TTL === undefined ? undefined : boundedInteger(
    env.LUVUS_WEB_TICKET_TTL,
    1,
    1,
    24 * 60 * 60,
    "LUVUS_WEB_TICKET_TTL",
  );
  const browserMaxDevices = boundedInteger(env.LUVUS_WEB_MAX_DEVICES, 2, 1, 8, "LUVUS_WEB_MAX_DEVICES");
  const origins = new Set(
    (env.LUVUS_WEB_ORIGINS ?? "")
      .split(",")
      .map((value) => value.trim())
      .filter(Boolean)
      .map(normalizeOrigin),
  );
  const here = path.dirname(fileURLToPath(import.meta.url));
  return {
    host: "127.0.0.1",
    port,
    luvusBin: env.LUVUS_BIN || "luvus",
    ...(env.LUVUS_HOME ? { luvusHome: env.LUVUS_HOME } : {}),
    ...(env.LUVUS_SESSION ? { session: env.LUVUS_SESSION } : {}),
    control: env.LUVUS_WEB_CONTROL === "1",
    origins,
    appDir: env.LUVUS_WEB_APP_DIR || path.resolve(here, "../../packages/app/dist"),
    browserTicketSeconds,
    browserMaxDevices,
    ...(env.LUVUS_WEB_PUBLIC_URL ? { publicUrl: normalizePublicUrl(env.LUVUS_WEB_PUBLIC_URL) } : {}),
  };
}

export function originAllowed(origin: string | undefined, host: string | undefined, configured: ReadonlySet<string>): boolean {
  if (!origin || !host) return false;
  let parsed: URL;
  try {
    parsed = new URL(origin);
  } catch {
    return false;
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return false;
  const normalized = parsed.origin.toLowerCase();
  return configured.has(normalized) || parsed.host.toLowerCase() === host.toLowerCase();
}

/**
 * Whether the bridge answers to this Host header: loopback on its port, or the
 * host of a configured origin or public URL. A page on another domain pointed
 * at 127.0.0.1 (DNS rebinding) sends its own name and is refused, as in the
 * native bridge.
 */
export function hostAllowed(host: string | undefined, port: number, config: Pick<BridgeConfig, "origins" | "publicUrl">): boolean {
  if (!host) return false;
  const allowed = new Set([canonicalHost(`127.0.0.1:${port}`), canonicalHost(`localhost:${port}`)]);
  for (const origin of [...config.origins, ...(config.publicUrl ? [config.publicUrl] : [])]) {
    allowed.add(canonicalHost(new URL(origin).host));
  }
  return allowed.has(canonicalHost(host));
}

/** Lowercase, without a default port: browsers omit it from Host. */
function canonicalHost(value: string): string {
  return value.trim().toLowerCase().replace(/:(?:80|443)$/, "");
}

function normalizeOrigin(value: string): string {
  const parsed = new URL(value);
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error(`LUVUS_WEB_ORIGINS contains unsupported origin: ${value}`);
  }
  return parsed.origin.toLowerCase();
}

export function normalizePublicUrl(value: string): string {
  const parsed = new URL(value);
  if (parsed.protocol !== "https:" || parsed.username || parsed.password || parsed.search || parsed.hash) {
    throw new Error("LUVUS_WEB_PUBLIC_URL must be an HTTPS URL without credentials, query, or fragment");
  }
  if (parsed.pathname !== "/") {
    throw new Error("LUVUS_WEB_PUBLIC_URL must not include a path prefix");
  }
  return parsed.toString().replace(/\/$/, "");
}

function boundedInteger(raw: string | undefined, fallback: number, minimum: number, maximum: number, name: string): number {
  if (raw === undefined) return fallback;
  const value = Number(raw);
  if (!Number.isSafeInteger(value) || value < minimum || value > maximum) {
    throw new Error(`${name} must be an integer from ${minimum} through ${maximum}`);
  }
  return value;
}
