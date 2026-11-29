import type { Handler } from "../src/unsworn.gen";

export const handler: Handler = async (req, ctx) => {
  const id = Number(req.params.id);
  const body = req.body as { amount: number };
  const requestId = req.headers["idempotency-key"] ?? crypto.randomUUID();

  const result = await ctx.call("dimedb.debit", {
    request_id: requestId,
    account: id,
    amount: body.amount,
  });

  return { status: 200, body: result };
};
