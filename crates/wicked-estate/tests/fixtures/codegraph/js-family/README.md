# Same-stem JavaScript migration input

These are transformed upstream codegraph inputs, not newly recorded bundle output and not Estate graph rows. The tests run the actual Estate index writer before asserting any legacy IDs or annotations.

Source: `../coverage/codegraph-1.6.4.sql`, SHA-256 `1d80f1c27d4d4c5cd925bdddf792b908a9bd0cfecddcaaf8c153ba31320bb09a`. The actual recorded JavaScript source bytes remain in `../coverage/repo/src/js/{sum,main}.js`. Tests copy sum.js unchanged to sum.cjs.

The one-copy input retains the three JS source files, clones the recorded sum.js File/function/contains/reference/unresolved facts for sum.cjs, and keeps recorded call edge 135 unchanged: main/run -> sum.js/total, confidence 0.9, resolvedBy import, line 4, column 9. New upstream clone IDs are visibly fixture-derived. No Estate symbol is supplied as an input node.

The 64-copy input repeats the exact sum.js source block 64 times, clones its recorded definition and associated upstream relationships with matching line offsets, and updates source size/hash/File extent. It exercises the real writer's ordinal bound. The test then erases observed +1 through +63 using the public store API and annotates actual +64. This is an explicitly constructed sparse history, not a claim about ordinary application overloads.

Input validation loads these statements with SQLite foreign-key enforcement enabled and preserves recorded edge 135. Schema creation precedes all inserts, and node rows precede their edge/reference rows. One-copy counts: 3 files, 6 nodes, 8 edges, 3 unresolved rows. 64-copy counts: 3 files, 69 nodes, 134 edges, 66 unresolved rows.

SQL SHA-256: one-copy `7c8732d59b3be7991c107f8da589c4f813c44416b3ccc7002c9dd9455f23c93c`; 64-copy `642790d94b299d3e364ff8280f0dfcf84780eeaee7135d70a85e7ad305389ec1`.

The transformed sum.cjs File row uses end_line 5, the copied source line count. The upstream recorded sum.js File row uses end_line 6; the cloned File extent is normalized, not a byte-identical copy of that row. Function spans and recorded call edge 135 are unchanged.
