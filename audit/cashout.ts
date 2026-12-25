/** A thin client for Cashout's public API, used the way any integrator would use it. */

export type Credentials = Readonly<{ client: string; operator: string; viewer: string }>;

export type Session = Readonly<{ app: string; credentials: Credentials; signal: AbortSignal }>;

/** A bank account as registered: the owner's own, or a payee's. */
export type BankDetails = Readonly<{ name: string; accountNumber: string; bankCode: string }>;

/** A cash-out request. */
export type CashoutRequest = Readonly<{ clientReference: string; amountMinor: string }>;

/** What Cashout answered for a cash-out request. */
export type CashoutReply = Readonly<{ status: number; cashoutId: string | null; providerReference: string | null }>;

type Role = keyof Credentials;

type Body = Readonly<Record<string, unknown>>;

type Reply = Readonly<{ status: number; body: Body }>;

const isBody = (value: unknown): value is Body =>
  typeof value === "object" && value !== null && !Array.isArray(value);

async function call(session: Session, role: Role, method: string, path: string, body?: unknown, base?: string): Promise<Reply> {
  const response = await fetch(new URL(path, base ?? session.app), {
    method,
    headers: { authorization: `Bearer ${session.credentials[role]}`, "content-type": "application/json" },
    body: body === undefined ? null : JSON.stringify(body),
    signal: session.signal,
  });
  const parsed: unknown = await response.json().catch(() => ({}));
  return { status: response.status, body: isBody(parsed) ? parsed : {} };
}

async function ok(session: Session, role: Role, method: string, path: string, body?: unknown): Promise<Body> {
  const reply = await call(session, role, method, path, body);
  if (reply.status < 200 || reply.status >= 300)
    throw new Error(`${method} ${path}: HTTP ${reply.status} ${JSON.stringify(reply.body)}`);
  return reply.body;
}

function field(body: Body, name: string): string {
  const value = body[name];
  if (typeof value !== "string") throw new TypeError(`${name}: expected a string`);
  return value;
}

const optionalField = (body: Body, name: string): string | null => {
  const value = body[name];
  return typeof value === "string" ? value : null;
};

/** Credits the client's wallet: the operator records a deposit. */
export async function fund(session: Session, owner: string, amountMinor: string, reference: string): Promise<void> {
  await ok(session, "operator", "POST", "/v1/deposits", { owner, currency: "ZAR", amountMinor, reference });
}

/** Registers the client's own bank account and has the operator verify it; returns its id. */
export async function verifiedAccount(session: Session, account: BankDetails): Promise<string> {
  const created = await ok(session, "client", "POST", "/v1/bank-accounts", account);
  const id = field(created, "bankAccountId");
  await ok(session, "operator", "POST", `/v1/bank-accounts/${id}/verify`, {});
  return id;
}

/** Registers a payee for the client; returns its id. */
export async function payee(session: Session, account: BankDetails): Promise<string> {
  return field(await ok(session, "client", "POST", "/v1/payees", account), "payeeId");
}

function cashoutReply(reply: Reply): CashoutReply {
  return {
    status: reply.status,
    cashoutId: optionalField(reply.body, "cashoutId"),
    providerReference: optionalField(reply.body, "providerReference"),
  };
}

/** Requests a withdrawal to the client's own verified account. */
export async function withdraw(session: Session, bankAccountId: string, request: CashoutRequest): Promise<CashoutReply> {
  return cashoutReply(
    await call(session, "client", "POST", "/v1/withdrawals", { ...request, bankAccountId, currency: "ZAR" }),
  );
}

/** Requests a payout to a payee, optionally through another base URL for concurrency tests. */
export async function pay(session: Session, payeeId: string, request: CashoutRequest, base?: string): Promise<CashoutReply> {
  return cashoutReply(
    await call(session, "client", "POST", "/v1/payouts", { ...request, payeeId, currency: "ZAR" }, base),
  );
}

/** What the operator found on the statement for a parked withdrawal. */
export type StatementFinding = "paid" | "not_paid";

/** The operator settles a parked withdrawal from statement evidence. */
export async function settle(session: Session, cashoutId: string, statementReference: string, finding: StatementFinding): Promise<void> {
  await ok(session, "operator", "POST", `/v1/withdrawals/${cashoutId}/settle`, { finding, statementReference });
}

/** Polls the cash-out's own history until its state is one of `states`; returns it. */
export async function waitForState(session: Session, reference: string, states: readonly string[], timeoutMs = 45_000): Promise<string> {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const reply = await call(session, "viewer", "GET", `/v1/cashouts/by-reference/${encodeURIComponent(reference)}/history`);
    const state = reply.body["state"];
    if (typeof state === "string" && states.includes(state)) return state;
    if (Date.now() > deadline) throw new Error(`cash-out stayed ${String(state)}; wanted ${states.join("|")}`);
    await Bun.sleep(100);
  }
}
