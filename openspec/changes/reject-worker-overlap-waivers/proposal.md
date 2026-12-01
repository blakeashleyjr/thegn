# Reject worker-authored overlap waivers

Chunk frontmatter is worker-controlled input. Its `overlaps:` values must not
disable collision checks against active sibling scopes. Intentional exceptions
continue through the separate authorized scope-override path.

This change closes the worker-authored waiver path. It does not provide exact
pair approvals or bind current dependency aliases to config revision, manifest
digest, or parent lineage; those remain follow-up work for the related pipeline
identity and override issues.
