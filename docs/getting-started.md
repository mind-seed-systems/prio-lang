# Getting started

Use a Linux checkout and the pinned tools. From the repository root, enter
the development shell and build the CLI:

```sh
nix develop
cargo build --locked -p prio-cli
export PATH="$PWD/target/debug:$PATH"
prio version
```

You can also use the [installed Nix package](../README.md#installing) with a
checkout for the example files. See [development](development.md#environment)
for toolchain and sandbox prerequisites without Nix. The examples on this
page use synthetic input and the default sandbox. They need no credentials,
database or capability grants.

## Check and inspect knowledge

```sh
prio check examples/knowledge.prio
prio fmt --check examples/knowledge.prio
prio inspect examples/knowledge.prio
```

The check reports the declarations it validated. The format check succeeds
silently on the checked-in source. Inspection displays the namespace,
schemas and records. Try `prio inspect --json examples/knowledge.prio` for
a machine-readable view. All three commands finish without running scripts.
Use the [document reference](spec/document.md#records) to write a typed
record of your own.

## Discover, build and run a subagent

```sh
prio agents examples/greeting.prio
prio build examples/greeting.prio
mkdir -p target
prio run examples/greeting.prio --input '{"name":"Ada","times":2}' --report target/greeting.json
```

Discovery lists `example.greeting/greet`. The build emits generated Rust,
assembly, the native executable and its manifest under
`examples/prio-out/greeting/`. The final command prints:

```text
1: Hello, Ada
2: Hello, Ada
```

The [greeting source](../examples/greeting.prio) declares a request schema,
an entry point and the script. Its return value
`{"greeted":"Ada"}` appears in the run report under `detail.values[0]`.
The [CLI reference](cli.md) describes exit codes and distinguishes build
artifacts, report files and files a script asks the host to write.

Change the input to `{"times":2}` and run the same command. Expect exit
status `126` and a `refused` report because `name` is required. Validation
happens before the guest starts, so it prints nothing. Use
[diagnostics](diagnostics.md) to look up codes from the checker or compiler.

## Continue

- Follow the [examples](../examples/README.md) for language essentials,
  host access, PostgreSQL and recorded integration fixtures.
- Use the [persistent index guide](indexing.md) to populate a store in one
  native run and query it in another.
- Read [capabilities](spec/host-interface.md#capabilities) before granting
  a program access to a host resource.
