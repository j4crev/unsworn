// Handler called by bench/run.py's "dimedb" group: forwards a transfer
// request to the embedded [dimedb] store via ctx.call("dimedb.transfer", ...).

import type { Handler } from "../../sdk/js/src/index.ts";

export const transfer: Handler = async (req, ctx) => {
  return { json: await ctx.call("dimedb.transfer", req.json) };
};
