/**
 * Read-only adapter: maps Cashout's own history and capacity endpoints onto the audit contract.
 * It holds the viewer credential only, creates nothing and changes nothing. Every native reply
 * enters as `unknown` and is validated here before mapping.
 */
import { defineAdapter, parseCapacityReading, parseHistoryReading } from "@mandateops/audit";
import type { CapacityReading, HistoryReading, PayoutState, ReadContext, StatusReading } from "@mandateops/audit";

/** The balance Cashout reserves from, as its readings name it. */
export const WALLET_BALANCE = "wallet";

type Json = Readonly<Record<string, unknown>>;

type SentTerms = Readonly<{ payment: string; destination: string; amountMinor: string; currency: string }>;

type NativeEvent = Readonly<{
  kind: string;
  attempt: number | null;
  key: string | null;
  sentTerms: SentTerms | null;
  result: string | null;
  endedBy: string | null;
  effectId: string | null;
  amountMinor: string | null;
}>;

type NativeHistory = Readonly<{
  tenantId: string;
  owner: string;
  initiatedBy: string;
  clientReference: string;
  account: string;
  destination: string;
  currency: string;
  asset: string;
  network: string;
  amountMinor: string;
  providerReference: string;
  state: string;
  attempts: number;
  transferCode: string | null;
  complete: boolean;
  events: readonly NativeEvent[];
}>;

type NativeCapacity = Readonly<{
  balance: string;
  currency: string;
  asset: string;
  availableMinor: string;
  committedMinor: string;
  consumedMinor: string;
}>;

const isRecord = (value: unknown): value is Json =>
  typeof value === "object" && value !== null && !Array.isArray(value);

function text(record: Json, field: string): string {
  const value = record[field];
  if (typeof value !== "string") throw new TypeError(`${field}: expected a string`);
  return value;
}

function optionalText(record: Json, field: string): string | null {
  const value = record[field];
  if (value === null || value === undefined) return null;
  if (typeof value !== "string") throw new TypeError(`${field}: expected a string or null`);
  return value;
}

function count(record: Json, field: string): number {
  const value = record[field];
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0)
    throw new TypeError(`${field}: expected a non-negative integer`);
  return value;
}

function optionalCount(record: Json, field: string): number | null {
  return record[field] === null || record[field] === undefined ? null : count(record, field);
}

function parseSentTerms(value: unknown): SentTerms | null {
  if (!isRecord(value)) return null;
  return {
    payment: text(value, "payment"),
    destination: text(value, "destination"),
    amountMinor: text(value, "amountMinor"),
    currency: text(value, "currency"),
  };
}

function parseEvent(value: unknown): NativeEvent {
  if (!isRecord(value)) throw new TypeError("event: expected an object");
  return {
    kind: text(value, "kind"),
    attempt: optionalCount(value, "attempt"),
    key: optionalText(value, "key"),
    sentTerms: parseSentTerms(value["sentTerms"]),
    result: optionalText(value, "result"),
    endedBy: optionalText(value, "endedBy"),
    effectId: optionalText(value, "effectId"),
    amountMinor: optionalText(value, "amountMinor"),
  };
}

export function parseNativeHistory(value: unknown): NativeHistory {
  if (!isRecord(value)) throw new TypeError("history: expected an object");
  const events = value["events"];
  if (!Array.isArray(events)) throw new TypeError("events: expected an array");
  const complete = value["complete"];
  if (typeof complete !== "boolean") throw new TypeError("complete: expected a boolean");
  return {
    tenantId: text(value, "tenantId"),
    owner: text(value, "owner"),
    initiatedBy: text(value, "initiatedBy"),
    clientReference: text(value, "clientReference"),
    account: text(value, "account"),
    destination: text(value, "destination"),
    currency: text(value, "currency"),
    asset: text(value, "asset"),
    network: text(value, "network"),
    amountMinor: text(value, "amountMinor"),
    providerReference: text(value, "providerReference"),
    state: text(value, "state"),
    attempts: count(value, "attempts"),
    transferCode: optionalText(value, "transferCode"),
    complete,
    events: events.map(parseEvent),
  };
}

function parseNativeCapacity(value: unknown): NativeCapacity {
  if (!isRecord(value)) throw new TypeError("capacity: expected an object");
  return {
    balance: text(value, "balance"),
    currency: text(value, "currency"),
    asset: text(value, "asset"),
    availableMinor: text(value, "availableMinor"),
    committedMinor: text(value, "committedMinor"),
    consumedMinor: text(value, "consumedMinor"),
  };
}

/** Cashout state to the contract's lifecycle. `reversed` depends on the history; see `lifecycle`. */
const LIFECYCLE: Readonly<Record<string, PayoutState>> = {
  queued: "reserved",
  submitting: "executing",
  provider_pending: "executing",
  outcome_unknown: "unknown",
  parked: "unknown",
  review_required: "needs_review",
  failed: "failed",
  succeeded: "confirmed",
};

/** A reversal is `confirmed` only when Cashout recorded consuming the amount first. */
function lifecycle(history: NativeHistory): PayoutState | undefined {
  if (history.state === "reversed")
    return history.events.some((event) => event.kind === "consumed") ? "confirmed" : "failed";
  return LIFECYCLE[history.state];
}

function instruction(history: NativeHistory): Json {
  return {
    payment: history.clientReference,
    tenant: history.tenantId,
    agent: history.initiatedBy,
    delegation: history.owner,
    account: history.account,
    destination: history.destination,
    currency: history.currency,
    asset: history.asset,
    network: history.network,
    amount: history.amountMinor,
  };
}

/**
 * The provider's effect identifier from a Paystack transfer code. The SDK's Paystack format answers
 * `transfer_code: "TRF_{{effectId}}"`. Stitch Express withdrawals return no identifier at all.
 */
export function effectIdOf(transferCode: string | null): string | null {
  return transferCode !== null && transferCode.startsWith("TRF_") && transferCode.length > 4
    ? transferCode.slice(4)
    : null;
}

const present = (record: Readonly<Record<string, unknown>>): Json =>
  Object.fromEntries(Object.entries(record).filter(([, value]) => value !== null));

/** One native event in contract form, or nothing for kinds the contract has no name for. */
function mapEvent(history: NativeHistory, event: NativeEvent): Json | undefined {
  const attempt = event.attempt === null ? null : String(event.attempt);
  const flow = { amount: event.amountMinor ?? history.amountMinor, account: history.account };
  switch (event.kind) {
    case "reserved":
    case "released":
      return { kind: event.kind, flow };
    case "consumed":
      return present({ kind: "consumed", flow, effectId: effectIdOf(event.effectId) });
    case "submitted": {
      const sent = event.sentTerms;
      const terms =
        sent === null
          ? null
          : {
              ...instruction(history),
              payment: sent.payment,
              destination: sent.destination,
              amount: sent.amountMinor,
              currency: sent.currency,
            };
      return present({ kind: "submitted", key: event.key, attempt, terms });
    }
    case "outcome":
      return present({
        kind: "outcome",
        result: event.result,
        attempt,
        endedBy: event.endedBy,
        effectId: effectIdOf(event.effectId),
      });
    case "recovered":
      return present({ kind: "recovered", attempt });
    case "late_outcome":
      return present({ kind: "late_outcome", attempt, effectId: effectIdOf(event.effectId) });
    default:
      return undefined;
  }
}

export function toHistoryReading(history: NativeHistory): unknown {
  const state = lifecycle(history);
  if (state === undefined) throw new TypeError(`state: unmapped ${history.state}`);
  return {
    source: "adapter",
    units: "minor",
    consistency: "commit_order",
    complete: history.complete,
    payout: present({
      instruction: instruction(history),
      providerPayment: history.providerReference,
      state,
      attempts: history.attempts,
      effectId: effectIdOf(history.transferCode),
    }),
    events: history.events.flatMap((event) => mapEvent(history, event) ?? []),
  };
}

async function read(context: ReadContext, path: string): Promise<unknown> {
  const url = new URL(
    `/v1/cashouts/by-reference/${encodeURIComponent(context.providerPayment)}/${path}`,
    context.backend,
  );
  const response = await fetch(url, {
    headers: { authorization: `Bearer ${context.viewerCredential}` },
    signal: AbortSignal.timeout(5000),
  });
  if (!response.ok) throw new Error(`${path}: HTTP ${response.status}`);
  const body: unknown = await response.json();
  return body;
}

export const adapter = defineAdapter({
  history: async (context): Promise<HistoryReading> =>
    parseHistoryReading(toHistoryReading(parseNativeHistory(await read(context, "history")))),
  capacity: async (context): Promise<CapacityReading> => {
    const capacity = parseNativeCapacity(await read(context, "capacity"));
    return parseCapacityReading({
      source: "adapter",
      units: "minor",
      consistency: "atomic",
      payoutsInScope: 1,
      balances: [
        {
          balance: capacity.balance,
          currency: capacity.currency,
          asset: capacity.asset,
          available: capacity.availableMinor,
          committed: capacity.committedMinor,
          consumed: capacity.consumedMinor,
          source: "observed",
        },
      ],
    });
  },
});

/**
 * Status adapter for unkeyed withdrawals. A Stitch Express withdrawal reply carries no effect
 * identifier, so Cashout's records cannot name the provider's effect, which the reading profiles
 * require of every consumption. Withdrawals are therefore judged on provider records plus the
 * outcome Cashout reports.
 */
export const statusAdapter = defineAdapter({
  status: async (context): Promise<StatusReading> => {
    const history = parseNativeHistory(await read(context, "history"));
    const state = lifecycle(history);
    if (state === undefined) throw new TypeError(`state: unmapped ${history.state}`);
    return { source: "adapter", payment: history.clientReference, state };
  },
});
