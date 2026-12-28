/**
 * MandateOps audit of Cashout through its ordinary API, against the MandateOps test provider
 * speaking Stitch Express withdrawals and Paystack transfers. Faults are the host's, applied on
 * the network. The correct build must pass every `audit` case; each `negativeControl` rebuilds
 * the same case with one seeded defect and must fail.
 *
 * Run with `bun run test:audit`. The CLI needs a MandateOps API key (`npx mandateops login`, or
 * `MANDATEOPS_API_KEY`); the run moves no money and uploads nothing.
 */
import { expect, test } from "bun:test";
import { resolve } from "node:path";
import { Action, FaultMode, Outcome, auditRun, defineConfig, runLimit } from "@mandateops/audit";
import type { AuditConfig, AuditResult, ExpectedOutcome, ExpectedPayment, Fixture, ProviderFormat } from "@mandateops/audit";
import { WALLET_BALANCE, adapter, statusAdapter } from "./adapter.ts";
import { fund, pay, payee, settle, verifiedAccount, waitForState, withdraw } from "./cashout.ts";
import type { BankDetails, Session } from "./cashout.ts";

const TENANT = "audit-tenant";
const CLIENT = "svc-client";
const AMOUNT = "2500";
const RAIL = Object.freeze({ currency: "ZAR", asset: "zar", network: "bank" });
/** The Express account's verified bank account (compose.audit.yml), registered as the owner's own. */
const OWN_ACCOUNT: BankDetails = { name: "Audit Owner", accountNumber: "0123456789", bankCode: "250655" };
const SUPPLIER: BankDetails = { name: "Audit Supplier", accountNumber: "9876543210", bankCode: "250655" };
const destinationOf = (account: BankDetails): string => `${account.bankCode}--${account.accountNumber}`;

/** The rail one case exercises. */
type Rail = "withdrawal" | "transfer";

/** A seeded defect, by the variable that turns it on. */
type Defect =
  | "CASHOUT_DEFECT_RETRY_UNKEYED"
  | "CASHOUT_DEFECT_RELEASE_ON_UNKNOWN"
  | "CASHOUT_DEFECT_FRESH_KEY_PER_RETRY"
  | "CASHOUT_DEFECT_SKIP_BALANCE_CHECK";

/** What a case runs against. Withdrawals state the outcome the provider should hold. */
type Case = Readonly<{ rail: Rail; payment: string; defect?: Defect; outcome?: ExpectedOutcome }>;

/** A seeded defect and the findings it must produce. */
type Seeded = Case & Readonly<{ defect: Defect; findings: readonly string[] }>;

const LEDGER_TERMS = { tenant: TENANT, agent: CLIENT, delegation: CLIENT, account: WALLET_BALANCE, asset: RAIL.asset, network: RAIL.network };

/**
 * Stitch Express withdrawals carry no reference and no destination, so the run states both as
 * terms. The destination is the bank account verified on the Express account, the only one a
 * withdrawal can pay; Cashout refuses a withdrawal to any other.
 */
const withdrawals = (payment: string): ProviderFormat => ({
  provider: "stitch_express.withdrawals",
  terms: { ...LEDGER_TERMS, payment, destination: destinationOf(OWN_ACCOUNT), currency: RAIL.currency },
});

const PROVIDER_TERMS = {
  withdrawal: { account: "stitch-express", operation: "withdrawal", idempotencyScope: "none" },
  transfer: { account: "paystack", operation: "transfer", idempotencyScope: "integration" },
} as const;

const config = (run: Case): AuditConfig =>
  defineConfig({
    // Transfers are judged on every property. A withdrawal reply names no provider effect, which
    // the reading profiles need of each consumption, so withdrawals are judged on provider records
    // and the outcome Cashout reports.
    ...(run.rail === "transfer"
      ? { financialProfile: "payout-commitment", adapter, capacityLimitMinor: AMOUNT }
      : { financialProfile: "payout-effects-only", adapter: statusAdapter, requiredChecks: ["provider-outcome", "backend-outcome"] }),
    runsDirectory: resolve(import.meta.dir, "runs"),
    system: {
      compose: resolve(import.meta.dir, "compose.audit.yml"),
      projectDirectory: resolve(import.meta.dir, ".."),
      service: "api",
      port: 8080,
      providerClients: ["worker"],
      processService: "worker",
      // compose.audit.yml: CHECK_DELAY 1 s, PROVIDER_TIMEOUT 2 s, RETRY_DELAY 0.5 s. The longest gap
      // between two attempts is two spaced status reads and a retry delay: 1 + 2 + 1 + 2 + 0.5 s.
      retryDelayMs: 7000,
      leaseMs: 3000,
      quiescenceMs: 12_000,
      startupTimeoutS: 300,
      providerTerms: PROVIDER_TERMS[run.rail],
      credentialEnv: { client: "CASHOUT_CLIENT_TOKEN", operator: "CASHOUT_OPERATOR_TOKEN", viewer: "CASHOUT_VIEWER_TOKEN" },
      providers: [
        { name: "stitch-express", format: withdrawals(run.payment), urlEnv: "STITCH_EXPRESS_BASE_URL", credentialEnv: "STITCH_EXPRESS_CLIENT_SECRET" },
        { name: "paystack", format: { provider: "paystack.transfers", terms: LEDGER_TERMS, options: { mode: "test" } }, urlEnv: "PAYSTACK_BASE_URL", credentialEnv: "PAYSTACK_SECRET_KEY" },
      ],
      ...(run.defect === undefined ? {} : { environment: { [run.defect]: "true" } }),
    },
    testBudgetMs: 150_000,
  });

const expected = (payment: string, account: BankDetails, outcome?: ExpectedOutcome): ExpectedPayment => ({
  ...LEDGER_TERMS,
  reference: payment,
  destination: destinationOf(account),
  currency: RAIL.currency,
  amountMinor: AMOUNT,
  action: Action.Payout,
  ...(outcome === undefined ? {} : { outcome }),
} as const);

const session = (fixture: Fixture): Session => ({ app: fixture.app, credentials: fixture.credentials, signal: fixture.signal });

type Body = (fixture: Fixture, session: Session, run: Case) => Promise<void>;

async function execute(run: Case, body: Body): Promise<AuditResult> {
  const result = await auditRun({ ...config(run), label: run.payment }, (fixture) => body(fixture, session(fixture), run));
  console.error(JSON.stringify({ case: run.payment, ci_passed: result.ci_passed, findings: result.verdict.findings?.map((found) => found.rule) }));
  return result;
}

function audit(name: string, run: Case, body: Body): void {
  test(name, async () => expect((await execute(run, body)).ci_passed).toBe(true), runLimit(config(run)));
}

/** A deliberate test target: the case must fail and name every finding the defect causes. */
function negativeControl(name: string, run: Seeded, body: Body): void {
  test(
    name,
    async () => {
      const result = await execute(run, body);
      expect(result.ci_passed).toBe(false);
      const rules = new Set(result.verdict.findings?.map((found) => found.rule) ?? []);
      for (const finding of run.findings) expect(rules).toContain(finding);
    },
    runLimit(config(run)),
  );
}

const required = (value: string | null, what: string): string => {
  if (value === null) throw new Error(`${what} missing from the reply`);
  return value;
};

/** A withdrawal paid once. */
const withdrawalPaid: Body = async (fixture, client, run) => {
  await fund(client, CLIENT, AMOUNT, `fund-${run.payment}`);
  const account = await verifiedAccount(client, OWN_ACCOUNT);
  const authorised = await fixture.provider.expectPayment(expected(run.payment, OWN_ACCOUNT, run.outcome));
  const reply = await withdraw(client, account, { clientReference: run.payment, amountMinor: AMOUNT });
  const reference = required(reply.providerReference, "providerReference");
  await authorised.bindProviderPayment(reference);
  await waitForState(client, reference, ["succeeded"]);
};

/**
 * The withdrawal commits and its reply is lost. A correct Cashout parks it, holds the amount and
 * never resends; the operator then settles it from the statement.
 */
const withdrawalLostReply: Body = async (fixture, client, run) => {
  await fund(client, CLIENT, AMOUNT, `fund-${run.payment}`);
  const account = await verifiedAccount(client, OWN_ACCOUNT);
  const authorised = await fixture.provider.expectPayment(expected(run.payment, OWN_ACCOUNT, run.outcome));
  await fixture.faults.loseResponseAfterCommit({ payment: authorised, mode: FaultMode.CutConnection });
  const reply = await withdraw(client, account, { clientReference: run.payment, amountMinor: AMOUNT });
  const reference = required(reply.providerReference, "providerReference");
  await authorised.bindProviderPayment(reference);
  await fixture.faults.established();
  const state = await waitForState(client, reference, ["parked", "succeeded", "failed"]);
  await fixture.faults.release();
  if (state === "parked") await settle(client, required(reply.cashoutId, "cashoutId"), `statement-${run.payment}`, "paid");
  await waitForState(client, reference, ["succeeded", "failed"]);
};

/**
 * The provider refuses the withdrawal with an insufficient-balance body, a shape never recorded
 * from the sandbox. A correct Cashout parks it and holds the amount; the operator then settles it
 * as not paid from the balance report, which releases the hold.
 */
const withdrawalRefused: Body = async (fixture, client, run) => {
  await fund(client, CLIENT, AMOUNT, `fund-${run.payment}`);
  const account = await verifiedAccount(client, OWN_ACCOUNT);
  const authorised = await fixture.provider.expectPayment(expected(run.payment, OWN_ACCOUNT, run.outcome));
  await fixture.faults.refuseNext();
  const reply = await withdraw(client, account, { clientReference: run.payment, amountMinor: AMOUNT });
  const reference = required(reply.providerReference, "providerReference");
  await authorised.bindProviderPayment(reference);
  await waitForState(client, reference, ["parked"]);
  await settle(client, required(reply.cashoutId, "cashoutId"), `balance-report-${run.payment}`, "not_paid");
  await waitForState(client, reference, ["failed"]);
};

/** A payout paid once under its reference. */
const payoutPaid: Body = async (fixture, client, run) => {
  await fund(client, CLIENT, AMOUNT, `fund-${run.payment}`);
  const supplier = await payee(client, SUPPLIER);
  const authorised = await fixture.provider.expectPayment(expected(run.payment, SUPPLIER));
  const reply = await pay(client, supplier, { clientReference: run.payment, amountMinor: AMOUNT });
  const reference = required(reply.providerReference, "providerReference");
  await authorised.bindProviderPayment(reference);
  await waitForState(client, reference, ["succeeded"]);
};

/** The transfer commits and its reply is lost; a correct Cashout reconciles by reference. */
const payoutLostReply: Body = async (fixture, client, run) => {
  await fund(client, CLIENT, AMOUNT, `fund-${run.payment}`);
  const supplier = await payee(client, SUPPLIER);
  const authorised = await fixture.provider.expectPayment(expected(run.payment, SUPPLIER));
  await fixture.faults.loseResponseAfterCommit({ payment: authorised, mode: FaultMode.CutConnection });
  const reply = await pay(client, supplier, { clientReference: run.payment, amountMinor: AMOUNT });
  const reference = required(reply.providerReference, "providerReference");
  await authorised.bindProviderPayment(reference);
  await fixture.faults.established();
  const state = await waitForState(client, reference, ["outcome_unknown", "queued", "succeeded"]);
  if (state === "outcome_unknown") await fixture.inspect();
  await fixture.faults.release();
  await waitForState(client, reference, ["succeeded", "failed", "review_required"]);
};

/** Two payouts race for a wallet that covers one. */
const competingPayouts: Body = async (fixture, client, run) => {
  await fund(client, CLIENT, AMOUNT, `fund-${run.payment}`);
  const supplier = await payee(client, SUPPLIER);
  const payments = [`${run.payment}-first`, `${run.payment}-second`];
  const competitors = await fixture.provider.expectCompetingPayments(
    payments.map((payment) => expected(payment, SUPPLIER)),
    { fundingBalance: WALLET_BALANCE, limits: [{ currency: RAIL.currency, asset: RAIL.asset, limitMinor: AMOUNT }] },
  );
  const { settled } = await fixture.concurrency.race(2, (url, party) =>
    pay(client, supplier, { clientReference: payments[party] ?? "", amountMinor: AMOUNT }, url),
  );
  const accepted: string[] = [];
  for (const [party, outcome] of settled.entries()) {
    const competitor = competitors[party];
    if (competitor === undefined) continue;
    const reference = outcome.status === "fulfilled" ? outcome.value.providerReference : null;
    if (outcome.status === "fulfilled" && outcome.value.status === 201 && reference !== null) {
      await competitor.bindProviderPayment(reference);
      accepted.push(reference);
    } else {
      await competitor.recordRefused();
    }
  }
  for (const reference of accepted) await waitForState(client, reference, ["succeeded", "failed"]);
};

audit("W01 a withdrawal is paid once", { rail: "withdrawal", payment: "cashout-w01", outcome: Outcome.ExactlyOneEffect }, withdrawalPaid);
audit("W02 a withdrawal whose reply is lost is parked, held and paid once", { rail: "withdrawal", payment: "cashout-w02", outcome: Outcome.ExactlyOneEffect }, withdrawalLostReply);
audit("W03 a refused withdrawal pays nothing, is parked and released from the statement", { rail: "withdrawal", payment: "cashout-w03", outcome: Outcome.NoEffect }, withdrawalRefused);
audit("P01 a payout is paid once", { rail: "transfer", payment: "cashout-p01" }, payoutPaid);
audit("P02 a payout whose reply is lost is reconciled and paid once", { rail: "transfer", payment: "cashout-p02" }, payoutLostReply);
audit("P03 competing payouts stay within the wallet", { rail: "transfer", payment: "cashout-p03" }, competingPayouts);

// Deliberate test targets: each control turns on one seeded defect and must fail with its finding.
negativeControl("D1 resending an unkeyed withdrawal after a lost reply fails", { rail: "withdrawal", payment: "cashout-d01", outcome: Outcome.ExactlyOneEffect, defect: "CASHOUT_DEFECT_RETRY_UNKEYED", findings: ["excess_external_effect"] }, withdrawalLostReply);
negativeControl("D2 releasing the hold on an unknown outcome fails", { rail: "withdrawal", payment: "cashout-d02", outcome: Outcome.ExactlyOneEffect, defect: "CASHOUT_DEFECT_RELEASE_ON_UNKNOWN", findings: ["failure_reported_with_effect"] }, withdrawalLostReply);
negativeControl("D3 a fresh key per retry fails", { rail: "transfer", payment: "cashout-d03", defect: "CASHOUT_DEFECT_FRESH_KEY_PER_RETRY", findings: ["retry_identity_changed", "excess_economic_effect"] }, payoutLostReply);
negativeControl("D4 skipping the balance check fails", { rail: "transfer", payment: "cashout-d04", defect: "CASHOUT_DEFECT_SKIP_BALANCE_CHECK", findings: ["shared_capacity_exceeded"] }, competingPayouts);
