# Result: recover the acceptance receipt for Stop and End

`run interrupt --target … --idempotency-key K` and `run cancel --target … --idempotency-key K` return the sequence of the event that fenced the conversation (`receipt_seq`). Retry with the same verb, original target and key to recover the same response, even after the turn drains or the conversation is cancelled. It is an acceptance receipt, not proof of settlement. A different target or action, including a send or reply on the same run, cannot reuse the key. Unkeyed calls retain their prior behavior.

The fencing event and the receipt are one journal append under the run lock; the journal keeps a private-key tag, not the literal operation key. No new state format or projection field is needed. The regression test restores the pre-End manifest after recording the request and verifies that replay repairs it and returns the original receipt without appending another request.

The Linux pinned-Pi smoke passed with a disposable format-5 home and the loopback model: distinct Stop keys competed for one turn, two concurrent End callers with the same key got one receipt, both receipts remained replayable after cancellation, and changed actions and targets were refused. Git and the one native transcript were retained. The CLI help snapshot and conversation control contract describe the new flags and receipt.
