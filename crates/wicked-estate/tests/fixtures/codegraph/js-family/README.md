# Same-stem JavaScript migration input

These are transformed upstream codegraph inputs, not newly recorded bundle output and not Estate graph rows. The tests run the actual Estate index writer before asserting any legacy IDs or annotations.

Source: `../coverage/codegraph-1.6.4.sql`, SHA-256 `1d80f1c27d4d4c5cd925bdddf792b908a9bd0cfecddcaaf8c153ba31320bb09a`. The actual recorded JavaScript source bytes remain in `../coverage/repo/src/js/{sum,main}.js`. Tests copy sum.js unchanged to sum.cjs.

The one-copy input retains the three JS source files, clones the recorded sum.js File/function/contains/reference/unresolved facts for sum.cjs, and keeps recorded call edge135 unchanged: main/run -> sum.js/total, confidence0.9, resolvedBy import, line4, column9. New upstream clone IDs are visibly fixture-derived. No Estate symbol is supplied as an input node.

The 64-copy input repeats the exact sum.js source block64 times, clones its recorded definition and associated upstream relationships with matching line offsets, and updates source size/hash/File extent. It exercises the real writer's ordinal bound. The test then erases observed +1 through +63 using the public store API and annotates actual +64. This is an explicitly constructed sparse history, not a claim about ordinary application overloads.

Input generation validated SQLite foreign keys and preserved recorded edge135. One-copy counts:3files,6nodes,8edges,3unresolved rows. 64-copy counts:3files,69nodes,134edges,66unresolved rows.

SQL SHA-256: one-copy `61c63f6089f36f63afee059c3a0b62228ed670b54cefdf2658054d1cb5c87034`; 64-copy `f5ee341ceca506223d426cfb66e77531f9fc82789e8155e2f344165efbbdef0d`.
