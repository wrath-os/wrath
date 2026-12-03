# 0050: A build has one key, from what it runs

Status: accepted, 2026-12-03. Replaces 0041.

## Context

A package had two keys (0041). The build key hashed what the build runs with: its recipe, its
environment, the script around the recipe's, the sandbox and its dependencies' paths. The
unresolved key hashed the recipe, its declared search paths and its dependencies' unresolved
keys, and a hint mapped it to the build key, so a plan found what was built without reading what
was inside any dependency.

The keys were written out by hand, in three places: the build key, the unresolved key a build
wrote its hint under, and the unresolved key a plan looked a hint up by. When fixed hash seeds
and fixed addresses went into the sandbox, the build key changed and the unresolved key didn't.
Every hint still named a build made in the old sandbox, so a world build took 58 seconds and
built nothing, and a machine applying it would have looked upgraded without being so. The
fix-up rules and the variables wrath's own code adds were missing from the unresolved key in the
same way, the list of sandbox settings in the build key was kept by hand too, and nothing checked
a hint once it was written. A generation recorded its packages' unresolved keys, so the plan's
"what a newer wrath rebuilds" was blind to the same changes.

## Decision

- A package has one key. Its key hashes its recipe, its dependencies by their paths, and how it
  runs: the script around the recipe's, every variable it runs with, and the digest of the code
  that sets up its sandbox and composes its view. The sandbox runs the same script and variables
  the key hashes, from one value. How many jobs a build runs is the one thing left out.
- What's done to a build's output after it's made is in its record's name as the digest of the
  fix-up code, as before. System actions hash the code that lowers them and the sandbox's digest.
- There are no unresolved keys and no hints. A plan, a build and every list of keys work out each
  package's key from the seed up, from its recipe and what its dependencies hold, and look the
  build up by that key, in the store's records or a cache's signed traces.
- What a key reads of a dependency, its directories, what's directly in `lib` and its `.pc` files,
  comes from the store, or when the dependency isn't there, from its listing. A cache's trace has
  one for each path, and a system's build keeps one beside the store for each path of every
  package it reached, which images, `install` and `apply --host` bring along with the records.
- A generation records the key each of its packages was built under, so a plan says which of them
  a newer wrath rebuilds, whether its recipes changed or how it builds did. One built with a
  package that isn't built yet has no key until that is, and counts as rebuilt.

## Consequences

- An upgrade that changes how builds run rebuilds what it changes, and the plan says so. A plan
  that says nothing changes means nothing does.
- Early cutoff stays: a dependent's key names its dependencies' paths, so an identical rebuild
  stops there.
- Working out every key costs about a millisecond a package on a builder: 0.3 seconds for the
  Framework's 196 packages, 0.45 for all of grapes, where finding them by hints took about the same.
- An edit to the code that sets up the sandbox or composes the view, comments and tests aside,
  rebuilds everything. Running a build and showing it are kept apart from that code, so work on
  output and progress rebuilds nothing; a test keeps the runner from changing what a build sees.
- A machine whose image came from before listings, with no cache, can't tell the tools its system
  was built with, and builds them. A cache, or a new image, fixes that.
- The hint code, two of the three hand-written keys and the actions' second keys are gone.

## Open

- The speed of a plan on a machine that fetches everything, where what a key reads comes from
  listings and traces instead of the store.
- Saying why a package rebuilds: its recipe, a dependency, or how wrath builds.
- A seeded simulation over synthetic graphs that checks a plan always finds what building from
  scratch would, and times plans far larger than grapes.

## Alternatives

- Keep the unresolved key and add the missing parts. That fixes today's case and leaves the next.
- Keep hints as a memo of working out a key, keyed by the recipe, the dependencies' outputs and the
  digest of wrath's code. Correct, but a second mechanism to save a few tenths of a second.
