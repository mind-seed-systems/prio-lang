# Notices

Prio is licensed under MIT OR Apache-2.0 (see `LICENSE-MIT` and
`LICENSE-APACHE`). This file records third-party material and influences.

## Lua

The pattern matcher in `crates/prio-rt/src/stdlib/lpat.rs` follows the
algorithm of the reference implementation of Lua 5.4 (`lstrlib.c`), and the
scripting language reproduces the documented behaviour of a subset of Lua 5.4.
Lua is distributed under the MIT license:

> Copyright © 1994–2024 Lua.org, PUC-Rio.
>
> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the "Software"), to
> deal in the Software without restriction, including without limitation the
> rights to use, copy, modify, merge, publish, distribute, sublicense, and/or
> sell copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in
> all copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
> FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS
> IN THE SOFTWARE.

No Lua source code is included. The reference interpreter is used only as an
external tool, by the test suite, to compare behaviour.

## Markdown-KV

The document format is inspired by Markdown-KV
(<https://github.com/NewSwell/markdown-kv>, MIT). No code from that project is
included.

## Rust crates

The `prio` toolchain depends on third-party Rust crates, resolved through
`Cargo.lock`. Their names, versions and licences are listed in
[docs/dependencies.md](docs/dependencies.md), which is generated from the
lockfile. None of them is vendored into this repository.

A compiled Prio program links only the Prio runtime (`prio-rt`), which depends
on the Rust standard library alone.
