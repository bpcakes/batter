# ADR-014: Reuse after two application consumers

Accepted 2026-10-31.

The source survey supported sharing panic-hook construction and bounded blocking admission. The applications differed in settings authority, startup diagnostics and exit mapping, so their composition roots stayed local.

## Stable adapter promotion

Experimental extraction and stable publication are separate decisions. Stable promotion requires two independent application roots exercising the proposed API, partial-startup and shutdown failures, and an external version contract. The original source survey established usage at specific pins. Deployment was unverified.
