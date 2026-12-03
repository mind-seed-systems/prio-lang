# The Prio scripting language

This specification applies to document formats 0.0.4, 0.0.3 and 0.0.1. The scripting
language is a subset of **Lua 5.4**. Its deliberate differences are listed
[below](#differences-from-lua). The reference for Lua's behaviour is the Lua
5.4 Reference Manual and the reference interpreter, version 5.4.7.

Every script that Prio accepts is syntactically valid Lua 5.4. Where this
document does not say otherwise, a construct means what it means in Lua, and
the conformance suite (`tests/conformance/lua`) runs the same code under the
reference interpreter and requires identical output.

Scripts are compiled, never interpreted: see
[architecture](../architecture.md).

## A module

All `script` sections of a document form one **module**, in document order.
The module belongs to that document. To organize a program, use multiple
script sections or local functions. Use [local package imports](packages.md)
to share functions across documents in format 0.0.4.

- The statements at the top level of the module run once, in order, before
  the entry point is called.
- `local` declarations at the top level are **module variables**: every
  function declared after them sees them, in the same script section and in
  the later ones. Scoping is Lua's: a name is visible after its declaration.
- `function name(...) ... end` at the top level declares a **module
  function**. Module functions are visible throughout the module, before and
  after the declaration, so functions may call each other in any order.
- The subagent's `entry` function is called with the run's input. Its first
  return value is the run's output.

## What is supported

### Values and types

`nil`, booleans, numbers (64-bit integers and 64-bit floats, as in Lua 5.4),
strings, tables, functions and host handles. `type()` reports `"nil"`,
`"boolean"`, `"number"`, `"string"`, `"table"`, `"function"` and, for a host
handle, `"userdata"`.

### Statements

`local` (with `<const>`), assignment including multiple assignment, function
calls, `do`, `while`, `repeat … until`, `if`/`elseif`/`else`, numeric `for`,
generic `for`, `function` and `local function` declarations (including
`function a.b.c()` and `function a:m()`), `return`, `break`.

### Expressions

Literals: `nil`, `true`, `false`, decimal and hexadecimal integers and
floats, short strings with every Lua escape, long strings. Operators, with
Lua's precedence and associativity: `or`, `and`, comparison, `|`, `~`, `&`,
shifts, `..`, `+ -`, `* / // %`, unary `not # - ~`, `^`. Table constructors,
indexing, calls (including `f{...}` and `f"..."`), method calls `o:m(...)`,
anonymous functions and closures.

### The library

| Group | Functions |
| --- | --- |
| basic | `print` `type` `tostring` `tonumber` `ipairs` `pairs` `select` `error` `assert` `pcall` `rawequal` `rawlen` `rawget` `rawset` |
| `string` | `len` `sub` `upper` `lower` `rep` `reverse` `byte` `char` `format` `find` `match` `gmatch` `gsub` |
| `table` | `insert` `remove` `concat` `sort` `unpack` |
| `math` | `floor` `ceil` `abs` `max` `min` `sqrt` `exp` `log` `fmod` `tointeger` `type` `pi` `huge` `maxinteger` `mininteger` |

String methods work through the colon syntax: `("x"):upper()`,
`s:format(...)`. Patterns are Lua patterns in full: character classes, sets,
`* + - ?`, anchors, captures and position captures, back-references, `%b` and
`%f`. `string.format` supports `%d %i %u %o %x %X %c %e %E %f %F %g %G %a %A
%s %q %%` with flags, width and precision.

The [host interface](host-interface.md) provides operations on supplied
values (`parse`, `encode`, `hash`, `prio`) and mediates effects
(`db`, `index`, `github`, `clock`, `out`, `agent`). Effects require
the applicable [capability request and grant](host-interface.md#capabilities).

## Semantics

### Numbers

- An integer is 64-bit two's complement. `+`, `-`, `*` and unary `-` on
  integers **wrap around** on overflow.
- `/` and `^` always produce a float. An operation with one integer and one
  float operand converts the integer to a float.
- `//` is floor division and `%` is floor modulo: the result of `%` has the
  sign of the divisor. Integer `//` by zero raises `attempt to divide by
  zero`; integer `%` by zero raises `attempt to perform 'n%0'`. Float
  division by zero follows IEEE 754.
- Comparisons between an integer and a float are mathematically exact: they
  never round the integer.
- A float converts to an integer only where an integer is needed (bitwise
  operators, string positions, `string.rep` counts, …) and only when it has an
  exact integer value in range; otherwise the operation raises `number has no
  integer representation`.
- A decimal integer literal that does not fit 64 bits is a float. A
  hexadecimal integer literal wraps around.
- Bitwise operators work on 64-bit integers. Shifts fill with zeros; a shift
  by 64 or more gives 0; a negative shift count shifts the other way.

### Text

- A string is an immutable sequence of **bytes**. `#s` is its length in
  bytes; positions count bytes from 1, negative positions count from the end.
  A string need not be valid UTF-8 inside a program.
- Strings compare byte by byte.
- A number is converted to a string by `..` and where the string library
  expects a string. An integer prints in decimal. A float prints as `%.14g`,
  with `.0` appended when that would otherwise read as an integer: `1.0`,
  `0.1`, `1e+15`, `-0.0`. Infinities print as `inf` and `-inf`.
- `tostring` of a table is `table: ` and an address; of a function,
  `function: ` and its name: the name it was declared with (`main`,
  `t.method`, `t:method`), the library name (`string.rep`), or `anonymous
  function`.

### Truth and equality

- `nil` and `false` are false. Everything else is true, including `0` and
  the empty string.
- `==` never raises. Numbers are equal when they have the same mathematical
  value (`1 == 1.0`); strings when they have the same bytes; tables and
  functions when they are the same object. Values of different types are
  different. NaN is not equal to itself.
- `and` and `or` evaluate their right operand only when needed and return one
  of their operands, not a boolean.

### Tables

- A table is a mutable object, passed and compared by reference.
- Any value except `nil` and NaN can be a key. A float key with an integer
  value is the same key as that integer. Assigning `nil` removes the key.
  Reading an absent key gives `nil`.
- `#t` is the number of consecutive non-`nil` values starting at index 1.
- `pairs(t)` visits the elements `t[1]`…`t[#t]` in order and then every other
  key **in the order it was inserted**. Assigning to a key that exists keeps
  its place; a key that was removed and is assigned again is inserted anew.
  The keys visited are the ones present when the traversal starts: a key
  removed during the traversal is skipped, a key added during it is not
  visited, and a value changed during it is seen as changed.
- `ipairs(t)` visits `t[1]`, `t[2]`, … until the first `nil`.
- `table.sort` is stable.

### Functions

- Arguments are evaluated left to right. A function called with fewer
  arguments than parameters gets `nil` for the rest; extra arguments are
  evaluated and discarded.
- A function may return any number of values. As in Lua, a call that is the
  last (or only) expression of a list contributes all its values; anywhere
  else, and in parentheses, it contributes exactly one.
- Functions are first-class values. A function is one object: it is equal to
  itself wherever it is mentioned, and can be a table key. A closure shares
  the variables it captures with the scope that declared them; each
  iteration of a loop has its own instance of the loop's variables.
- Calls nest at most 10 000 deep, counting the entry point. Beyond that, the
  call raises `stack overflow`, an ordinary error. Library functions do not
  count; a call in a `return` statement does.

### Evaluation order

Operands, arguments, the fields of a table constructor and the expressions of
an assignment are evaluated **left to right**. In a multiple assignment, every
expression on both sides is evaluated before anything is stored, and the
targets are then stored left to right.

### Errors

- `error(v)` raises `v`. When `v` is a string, the position `file:line:` of
  the call is put in front of it; `error(v, 0)` adds nothing and
  `error(v, 2)` uses the position of the caller of the running function. A
  function that the library called (through `pcall`, `table.sort` or
  `string.gsub`) has no caller in the program, and level 2 then adds nothing.
- A failed operation raises a string of the form `file:line: message`, with
  Lua's wording: `attempt to index a nil value (local 'x')`, `attempt to
  perform arithmetic on a nil value (field 'count')`, `attempt to compare
  number with string`. Indexing, calling, arithmetic, bitwise operations,
  concatenation and `#` say what they were applied to when it is a variable
  (`local`, or `upvalue` for a variable of an enclosing function or of the
  module), an indexed value (`field 'name'` for a string literal key,
  `field 'integer index'` for an integer literal from 0 to 255, `field '?'`
  for any other key) or a missing method (`method 'name'`).
- A library function that rejects an argument raises `bad argument #n to
  'name' (…)`. Called with the method syntax, it does not count the object:
  `("x"):rep({})` has a bad argument #1.
- A failed host call raises a record with at least `kind`, `message` and
  `retryable` (see the host interface).
- `pcall(f, ...)` calls `f` and returns `true` and its results, or `false`
  and the error value. What `f` already did stays done: `pcall` undoes
  nothing.
- An error that reaches the entry point ends the run as *failed*. The host
  receives the error value and a traceback of Prio functions and lines. For
  people, the failure reads as the error value when that is a string or a
  number, as `kind: message` when it is a record with those fields, and as
  `(error object is a table value)`, with the type it has, otherwise.
- **Cancellation** is not an error: `pcall` does not catch it. A cancelled
  program unwinds from the host call that reported the cancellation to the
  entry point and ends.

### nil, absence and NULL

`nil` is the absence of a value, and there is no other "null":

- a table field holding `nil` does not exist;
- a JSON `null` and a database `NULL` reach a program as `nil`, so a record
  field that was null is absent, and a `nil` sent out becomes `null`;
- a list position that held `null` is a hole: `#` and `ipairs` stop there.

A query result names its columns separately, so that a column that was NULL
in a row can be told from a column that was never selected (see the host
interface).

## Differences from Lua

Every script Prio accepts is valid Lua. These are the places where the same
code means something else, or where Prio defines what Lua leaves open.

### Stricter

| Prio | Lua |
| --- | --- |
| A name that is not declared is a compile-time error, for reading and for assigning. There are no implicit globals. | Reads give `nil`; assignments create a global. |
| `function name` at the top level declares a fixed module function, visible throughout the module. Declaring it twice or assigning to it is an error. | It assigns to a global variable, at the time the statement runs. |
| `string`, `table`, `math` and the host namespaces are fixed names, not tables: `local s = string` is an error, their members cannot be assigned. | They are ordinary tables. |
| A host function can only be called; it cannot be stored or passed. | — |
| A string is never converted to a number implicitly: `"10" + 1` raises, a library function that needs a number does not take a string, and `math.tointeger("3")` is `nil`. | Arithmetic and the library convert strings that look like numbers. |
| The number of arguments of library and host calls is checked at compile time where it is visible. | Checked at run time. |
| `table.insert(t, pos, nil)` raises. | It leaves a hole. |

### Defined where Lua leaves it open

| Prio | Lua |
| --- | --- |
| `pairs` order is deterministic (sequence, then insertion order), over a snapshot of the keys. | Order is unspecified; adding keys during traversal is undefined. |
| `#t` is the length of the run starting at 1. | Any border, when the table has holes. |
| Operands and arguments are evaluated left to right; multiple assignment stores left to right. | Order is unspecified. |
| `table.sort` is stable and never raises `invalid order function`. | Not stable. |
| NaN prints as `nan`. | `nan` or `-nan`, by sign bit and platform. |
| A numeric `for` whose start, limit or step is NaN does not run. | Runs once, never or without end, depending on which of the three is NaN and on the other two. |
| The call depth limit is 10 000 and reaching it is an ordinary error. | About 200 000 Lua calls; C stack limits differ. |

### Different

| Prio | Lua |
| --- | --- |
| `tostring(f)` of a function is `function: name`. | `function: 0x…` |
| A call in a `return` statement is an ordinary call and counts toward the call depth. | A tail call replaces the frame of its caller, so recursion written that way has no depth. |
| An operand is described in an error message as the program wrote it: a `<const>` variable is a `local`, and a key that is not a literal is `field '?'`. | The compiler folds constant expressions and replaces constant variables by their values first, so `t[1 + 1]` is an `integer index` and a `<const>` variable holding `nil` has no description. |
| Error positions name the `.prio` file. | They name the chunk. |
| A library function called through `pcall`, `table.sort` or `string.gsub` reports no position of its own. | Same, for C functions. Listed because Prio's library is not written in C. |

### Unsupported constructs

Each of these is rejected at compile time with a diagnostic that names it.

| Construct | Diagnostic |
| --- | --- |
| Variadic functions and `...` | P2011 |
| `goto` and labels | P2012 |
| `<close>` variables | P2013 |
| Metatables (`setmetatable`, `getmetatable`), `require`, `load`, `dofile`, coroutines, `io`, `os`, `debug`, `utf8`, `next`, `xpcall`, `collectgarbage`, `_G`, `_ENV` | P2010 |
| Library functions not listed above | P2002 |

Integer and float `for` loops, integer division, bitwise operators and the
rest of Lua 5.4's arithmetic are supported in full.

### Memory

Values are reference-counted. A table or closure is freed when nothing refers
to it. A cycle of tables or closures that refer to each other is not freed
until the program ends. Programs run to completion in bounded time, so this is
a limit on how much garbage a run may make, not a leak that accumulates.

## Static checks

`prio check` reports, without compiling:

- syntax errors (P1xxx);
- undeclared names, unsupported constructs, misuse of namespaces, wrong
  argument counts for library and host functions (P2xxx);
- contract problems: a missing entry point, unknown schemas, host calls that
  need a capability the contract does not request (P3xxx).

`prio build` additionally reports what the Rust compiler finds in the
generated code and that concerns the program (P9xxx): locals that are never
used, assignments whose value is never read, code that can never run,
functions that are never called. See [diagnostics](../diagnostics.md).
