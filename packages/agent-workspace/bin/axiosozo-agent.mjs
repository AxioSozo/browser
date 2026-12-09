#!/usr/bin/env node
import { main } from "../src/cli.mjs";

main().then(code => { process.exitCode = code ?? 0; }, error => {
  process.stderr.write(`axiosozo-agent: ${error?.message ?? error}\n`);
  process.exitCode = 1;
});
