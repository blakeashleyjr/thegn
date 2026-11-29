# Attribute main-loop wakeups

Issue: THE-2775A

The host already records total loop wakes and per-channel message drains, but
its debug output cannot distinguish distinct loop turns from message volume or
identify input, elapsed poll deadlines, and bare waker pulses. Add source wake
rates to the existing perf debug surface while preserving the blocking idle
poll path.

This slice instruments and exposes wake causes. Runtime sampling is still
needed to establish the top idle source and justify changing any producer.
