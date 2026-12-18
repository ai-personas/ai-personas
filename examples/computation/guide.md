# Use an integer-sum tool

This is operator-supplied procedural guidance, not persona-defining prose or an
execution grant. Import this guide and `sum-u32.wat` as separate supporting assets
with their actual authorship and access policies. Locate their accepted exact
references through the runtime's bounded asset discovery/read interface.

Before using this tool, inspect its scope. The program sums unsigned decimal
integers from 0 to 4294967295, separated by ASCII spaces, commas, tabs or newlines.
Repeated delimiters are harmless; an
empty list returns zero. Negative values, fractions, non-ASCII text, unsupported
characters and out-of-range values fail. It does no unit conversion or domain
validation. Check that summing the values is appropriate to the request.

Read this complete guide and locate the exact `asset:<id>@<rev>` reference for
`sum-u32.wat` through `asset.list`, `asset.find`, or `asset.read`. Before
running the module, you may call `compute.inspect` with
`{"program": "asset:<id>@<rev>"}` to inspect its declared imports, exports, and
function signatures without executing it. The tool is an import-free
`compute.wasm.v1` WebAssembly program (`memory` and `run(i32, i32) -> i64`) with
no filesystem, network, or model access.

To execute the sum, emit a `compute.run` operation in `DecisionV4.operations`
with the exact retained program reference and UTF-8 input string
(`{"program": "asset:<id>@<rev>", "input": "..."}`). Because `compute.run` is an
external outbox effect, wait for the fresh decision carrying the immutable
execution receipt before reporting results. Confirm success, inspect the actual
output, check its plausibility, and report the input, output, exact program
reference, and limits. If execution fails or the result is uncertain, report the
observed problem and preserve its limits. A proposed call or predicted answer
does not establish an executed calculation.

Declare archive and character choices explicitly in `DecisionV4.maintenance`
(`no_change`, or `detailed` with `character` and `archive` slots). A saved
result may be a task asset without any character refinement; revise character
weights or personal archive notes only if you judge that useful. Successful
execution does not establish independent assurance, source-data accuracy, or
acceptance.
