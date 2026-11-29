// Handlers called by bench/run.py's "dimedb" group: forward transfer and
// point-read requests to [dimedb] via ctx.call("dimedb.*", ...).

import type { Handler } from "../../sdk/js/src/index.ts";

export const transfer: Handler = async (req, ctx) => {
  return { json: await ctx.call("dimedb.transfer", req.json) };
};

export const getAccount: Handler = async (req, ctx) => {
  const key = Number(req.query.key ?? 1);
  return { json: await ctx.call("dimedb.get.accounts", { key }) };
};
