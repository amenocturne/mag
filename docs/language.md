# MAG language reference

MAG is a small, typed, expression-oriented language. A program evaluates pure, immutable values from namespaced modules and returns one artifact. This reference covers the supported author-facing language; compiler implementation structures are intentionally not public API. What an artifact means is decided by the application that embeds MAG, not by the language.

See [Compiling MAG](compiling.md) for the standalone compiler, [Errors](errors.md) for diagnostics, and the [core part of the MAG Book](<../book/01. core/README.md>) for a guided introduction.

## Modules and data

Imports are declarations, not runtime values. Each supported form has a distinct visibility effect:

```mag
import core.types        // open every direct export and permit core.types.name
import core.map.{}        // qualified-only
import core.validated.{valid, invalid as reject} // selected local names
import core.set as sets   // static namespace alias; only sets.name is permitted
import core.types.{some as `_`} // suppress an automatic spelling from an open import
```

Imports compose order-independently. Suppressions affect only automatic names from a bare import, not explicit selectors. Namespace roots, namespace aliases, builtins, local declarations, and opened or selected exports share one collision domain; collisions are errors, never source-order choices. Within that domain values are overloadable: imported values and local `let` bindings of one name collide only when two of them have the same type, and otherwise form one overload set resolved at each use by the ordinary overload rules. This holds for open, selective, and renamed imports alike. Types are not overloadable: two different types imported under one name collide. The same type imported under one name by several paths, directly and through transparent aliases, is one binding; a `newtype` is a distinct type. Any pairing of a value with a type, of an import with a local type declaration, or of either with a builtin, namespace root, or alias is a collision by spelling. Collisions among imported values, or among imported types, are reported after the imported modules are evaluated, when the types are known; all others are reported before any module is evaluated. Use qualified-only imports, narrower selectors, selector or namespace renames, or `as _` to repair them. `import m.*` is not syntax.

Qualified references require a matching direct import. Visibility is non-transitive: importing a module does not expose the dependencies that module imported. Every module evaluates once per compilation, circular imports are rejected, and only its direct top-level declarations are exports. An unresolved name remains an error even when diagnostics statically suggest sorted candidate imports; candidate discovery parses files without evaluating their bindings, dependencies, or file inputs.

Declare nominal records and algebraic data types with `type`:

```mag
type Finding {path: String, summary: String}
type Failure {reason: String}
type Decision = Finding(Finding) | Failure(Failure)
```

Algebraic alternatives are owned by their declared ADT. Construct one through the owner, such as `Decision.Finding(finding)` or `Decision.Failure(failure)`; a payload is never accepted as though it were the owner value.

`Owner.Constructor(arguments)` is the only construction form. The owner is resolved as an ordinary type name after imports, so a local, imported, qualified, namespace-aliased, or transparently aliased name all work, in any expression position and without an annotation. A generic owner's type arguments may be written, `Result<String, Int>.Ok(42)`, or omitted and inferred as for a generic call: from the payload (`Option.Some(42)`), from the expected type where one exists (an annotation, parameter, record field, function result, or established list element type), or from both together. The arguments of one call, its expected result type, and the fields of one construction are solved together, so `same(Box.Empty, 1)` with `same<T>: fn(Box<T>, T) -> Bool` infers `Box<Int>`; inference does not extend beyond the call expression. A parameter that neither determines is an error that asks for the explicit form; a disagreement between payload and expected type is a type error. An alternative declared as a bare name, as in `type Flag = Off | On(Int)`, has no payload and is constructed as `Flag.Off`, with no argument list; `Flag.Off()` and `Flag.Off(nil)` are rejected. Any other constructor is applied to its payload, and naming it without arguments (`Flag.On`) is an error: one argument is the payload (including `nil` where the declared payload is `Unit` or a type parameter instantiated to `Unit`, as in `Box<Unit>.Full(nil)`), several arguments form the constructor's tuple payload. `C()` is not a declaration form. `type Single = Only` declares a sum with one alternative, constructed as `Single.Only`. A leading `|` is optional, including before a single alternative. A `|` between alternatives must have a constructor on each side. A bare alternative has the type identity, constructor identity, and serialized form of the same alternative declared with a `Unit` payload. A constructor declared with an inline record payload, `C {a: A, b: B}`, takes its fields by name, `Owner.C(a: x, b: y)` or `Owner.C {a: x, b: y}`, or by position in declared order, `Owner.C(x, y)`; mixing the two in one construction is an error.

Constructors are scoped by their ADT rather than by the module. A bare `Constructor(...)` is an ordinary call and never constructs, two ADTs in one module may declare the same constructor name, and a constructor never collides with a function, import, or type of the same name. Constructor names are unique within one ADT. A constructor is not a function value. `(A, B)` is an anonymous all-of product type, not a nominal declaration. Product components are positional, so `(T, T)` has two distinct occurrences of `T`.

`value.field` reads a field of a record, after any expression: `finding.path`, `make().path`, `first(findings).path`. The checker must know the record's type and that it has the field. An ADT value is matched first. `get(value, "key")` is for JSON only, where a key may be missing and then reads as `null`.

A name before a dot can also be a module, an alias, or a type. A name bound around the expression (a parameter, a local `let`, a `match` binding) comes first, so inside `|sets| => sets.size` the parameter's field is read even when a module is imported as `sets`. Any other dotted path is resolved after imports: a value named by the whole path, then a constructor of an owner type, then field access on the longest prefix that names a value. No path has two of these meanings, because a module, a value, and a type of one name collide or are reported as ambiguous.

`alias Label = String` gives `String` another name. An alias can have parameters, as in `alias Pair<T> = (T, T)`. It stands for the target type after substitution. Compatibility, inference, construction, type descriptors, schemas, and semantic IDs see the target type.

`newtype UserId = String` retains a distinct nominal identity with the target's runtime representation. There is no implicit conversion in either direction, including through a `let` annotation or function argument. Expression ascription is the explicit one-boundary operation: `(raw: UserId)` introduces the newtype and `(id: String)` eliminates it. Unrelated newtypes cannot be converted directly. Newtype descriptors and semantic IDs retain the qualified owner and differ from their target and from separately declared newtypes.

The name of a constructor can also be a [type for that one case](<../book/01. core/03. Types.md#one-case-as-a-type>).
For example, `let yes: Vote.Yes = Vote.Yes(3)` keeps the tag of a single
alternative of `type Vote = Yes(Int) | No(Int)`. Without that context
the constructor produces the whole sum. An existing sum cannot implicitly
narrow to a case, and an existing case cannot implicitly widen to its sum.

Eliminate an ADT with an exhaustive `match`. Each case names one constructor, binds its payload at that constructor's concrete type, and produces the same result type:

```mag
let describe: fn(Decision) -> String = |decision| => match decision {
  case Finding(finding) => finding.summary,
  case Failure(failure) => failure.reason,
}
```

A case has the shape `case Constructor(binding) => expression`, or `case Constructor => expression` for an alternative without a payload; each form is rejected for the other kind of constructor. The name has to be that of a constructor of the scrutinee's type, so a misspelled one is an error and never a binding.

The last case may be `case _ => expression`, for anything else. It takes all constructors without a case of their own and binds nothing:

```mag
let is_failure: fn(Decision) -> Bool = |decision| => match decision {
  case Failure(_) => true,
  case _ => false,
}
```

A case after it is an error, and so is `case _` when every constructor already has a case, because it could never be chosen. A constructor cannot be called `_`. A `match` with `case _` stays valid when its type gets another constructor; leave it out where that constructor should make somebody think.

Without `case _`, every constructor needs a case. Missing, repeated, foreign, or non-nominal cases are rejected while checking. Evaluation selects the case from constructor evidence retained by MAG, never from a user-authored string field. Generic ADT instantiations retain their owner and constructor identities during exhaustiveness checking. Type parameter names must be unique within one parameter list.

Ordinary strings interpret `\n`, `\t`, `\\`, and `\"`. Triple-quoted strings are raw and may span lines; quotes, `$`, and backslashes inside them have no special meaning. <code>strip_margin</code> follows Scala's margin convention, removing leading whitespace through `|` while preserving line breaks:

```mag
let script = strip_margin("""|set -e
                               |echo 'export PATH="$HOME/.local/bin:$PATH"'
                               |find . \( -name '*.mag' -o -name '*.md' \)""")
let command = replace(script, "\n", " ")
```

## Native data collections and equality

`[...]` constructs the single native `List` representation. Parenthesized comma-separated values construct a product such as `(A, B, ...)`. Every comma-separated form enclosed in delimiters (lists, tuples, call and constructor arguments, type and generic argument lists, import selectors, lambda parameters, fields, and `match` arms) may span lines, and a comma after its last element is optional; a comma between elements is required, except that fields and `match` arms may be separated by a line break instead. A nominal record value uses `Type {field: value}`; a generic record uses `Type<A, B> {field: value}`. Braced fields without a nominal type name are blocks, not anonymous record values. Use `Map<K, V>` for homogeneous dynamically keyed data.

Native `Map<K, V>` and `Set<T>` values have no literal syntax. Import `core.map.{}` or `core.set.{}` and construct them through those ordinary modules. Map/Set lookup, membership, count, and insertion do not reveal storage order; no ordered fold or enumeration API is exposed. Inserting an equal existing key or member is an evaluation error. Map and Set equality is extensional and unordered.

`=` performs exact recursive equality over concrete data. Both sides must have the same type, which is checked statically: a newtype never compares with the type it wraps, nor a record with another record that has the same fields. At evaluation, constructors and contents decide: values of two constructors differ even with equal payloads, products/lists are compared positionally, and Floats by their bit patterns. Two `TypeDescriptor`s are equal when they are the same type, whatever they look like: two records with the same fields are not, nor is a newtype equal to its target, or `Map<A, A>` to `(A, A)`. A transparent alias is its target. `SemanticTypeId`s compare too, and so do records and lists with either in them. A map key or set member cannot have one, because `core.map.empty` and `core.set.empty` ask for a type with a descriptor of its own. Functions, type tags and schemas, packed compiler values, artifacts, and data containing any of these are rejected statically. A `TypeTag<T>` says in its type which type it stands for, so there is nothing to compare; `type_evidence(tag)` gives a value that can be. Generic functions that use equality carry this requirement to each instantiation.

Artifact serialization is deterministic but does not make collection order observable. String-keyed maps become canonically keyed JSON objects; other maps and sets use reserved `$mag` envelopes whose entries are sorted only while serializing.

`same_origin(a, b)` compares record constructions within this compilation.
A reference to a concrete record shares its origin, a fresh construction
gets a new one, and `assoc` keeps the origin for an unchanged field. See
[records and updates](<../book/01. core/01. Pure Typed Data Manipulation Language.md>)
for how this interacts with nested fields and generic bindings.

## Checked type evidence

The name of a type is not a value, so `str(Int)` is a type error, and a
value may have the name of a type.

`type_tag<T>()` produces a checked `TypeTag<T>` witness. `type_evidence(tag)`
returns its opaque `TypeDescriptor`, `type_id(descriptor)` its semantic identity,
and `type_schema(tag)` its validation schema. These low-level APIs retain their
witness arguments; ordinary library constructors such as `identity<T>(id)`
select types through explicit generic arguments instead.

A nominal type is named after the module that declares it, as in
`core.types.Option`. The program itself is not a module, and its types are named
`<program>.Finding`. No module can have that name, so a type of the program is
never the type of a module it imports, whatever that module is called. The
record a constructor declares inline has a colon after the module, as in
`<program>:Decision.Rejected`, so it is never the type `Rejected` of a module
called `Decision`.

`type_shape` of the module `core.type_shape` shows one layer of a type as an
ordinary value to `match` on. The types inside that layer are
`TypeDescriptor`s, so a program goes deeper by asking for their shape in turn:

| Constructor of `TypeShape` | Holds |
| --- | --- |
| `Primitive(String)` | `Unit`, `Bool`, `Int`, `Float`, `String` or `JsonValue` |
| `Record {name, arguments, fields}` | the fields as `TypeMember`s |
| `Newtype {name, arguments, target}` | the type it is declared with |
| `Sum {name, arguments, constructors}` | the constructors as `TypeMember`s, with their payloads |
| `List(TypeDescriptor)`, `Set(TypeDescriptor)` | the type of the elements |
| `Map {key, value}` | both types |
| `Product(List<TypeDescriptor>)` | the types of the parts, in order |

A `TypeMember` is a record of a `name` and a `type`. Fields and constructors
come in the order of their names, because the order of a declaration is not a
part of the type. A constructor without a payload has the payload `Unit`. The
`name` of a type is its full name, such as `core.types.Option`, and `arguments`
are the types it is applied to. A transparent alias has the shape of its target.

```mag
import core.type_shape.{type_shape}

let is_pair: fn(TypeDescriptor) -> Bool = |of| => match type_shape(of) {
  case Product(parts) => (=)(count(parts), 2),
  case _ => false,
}
```

Two more operations make something from a descriptor. `list_type(descriptor)`
is the descriptor of the `List` of that type, and `descriptor_schema(descriptor)`
its validation schema. Nothing makes a value of a type from its descriptor.

`packed_path_strings(packed, path, list)` inspects a record path inside a
compiler-packed value: the path must hold a String or, when `list` is true, a
`List<String>`. Missing paths and wrong shapes fail during compilation; the
operation does not reinterpret arbitrary packed values as typed application data.
Packed values cannot be forged by building a map with matching fields; only the
operations that produce them do so.

## Bindings and lexical blocks

Bindings use `let`, with an optional type annotation:

```mag
let prefix = "hello"
let message: String = str(prefix, " world")
```

A source file and every braced expression block are lexical blocks. Each direct `let name = value` declaration adds one immutable typed binding to that block; a block's final expression is its value. `let` is not valid as an ordinary argument, list item, or unbraced branch. Use a block or extract a helper function when an expression needs several declarations.

Peer declarations are mutually visible, so functions can call later functions and form mutually recursive families. Strict values remain eager: acyclic forward references are scheduled automatically, while an eager initialization cycle is rejected. A name denotes typed overloads, so the same spelling may be used for different semantic types but not twice for the same type.

Function types use `fn(A, B) -> C`; function values use `|a, b| => expression`. Generic parameters follow the binding name:

```mag
type Entry<K, V> {key: K, value: V}
let entry<K, V>: fn(K, V) -> Entry<K, V> = |key, value| =>
  Entry<K, V> {key: key, value: value}
```

A lambda has no type syntax of its own. It takes its parameter types, and what
is known of its result type, from the type expected where it is written: the
annotation of a binding, a parameter, a record field, constructor payload, or
list element, the result of a function, or an ascription. Blocks and the
branches of `if` and `match` pass that type on. A lambda that is called where it
is written takes its parameter types from the arguments.

A generic call checks its other arguments first, then uses its expected result
type, and only then checks its lambdas. By then the type of every parameter must
be known in full; what is still open in the result type comes from the body. If
the arguments that are not lambdas fit several overloads, the one without type
parameters is preferred as usual, and otherwise the call is an error: the body
of a lambda never selects an overload. An empty list doesn't determine a type,
so `fold(|out, item| => ..., [], items)` needs an expected result type or a
typed initial value. The explicit form is an ascription,
`(|a, b| => expression): fn(A, B) -> C`.

The body of a generic function sees its type parameters, so a generic function
declared inside it may not reuse one of their names, at any depth. With
`outer<T>` around it, `inner<T>` is an error that points at both declarations;
write `inner<U>`. Functions that are not nested may share names, and so may type
declarations.

A call without angle brackets infers every generic argument as before. An
immediate named call may instead supply the complete declared list, such as
`entry<String, Int>("answer", 42)`, and may put `_` in any position that should
still be inferred, such as `entry<String, _>("answer", 42)`. Once angle
brackets are present, every declared generic position must appear: trailing
omission is not shorthand. Explicit call arguments participate in overload
selection and work through qualified module names and import aliases. The form
specializes only that immediate call; it does not create a specialized
function value.

A call may leave a type parameter open. In `let empty = none()`, every use of
`empty` then says its type for itself, as with `[]`: it can be an `Option<Int>`
in one place and an `Option<String>` in another.

Ordinary word identifiers use snake_case without quoting. Backticks are reserved for names that genuinely require escaping, such as a module-qualified symbolic operator like <code>m.`>>>`</code>. A field may be named `type` without them, as in `port.type`.

Symbolic operators may be used as ordinary values and called with parentheses, or declared with a fixity and applied infix. `left op right` is the ordinary binary call `(op)(left, right)`, not a curried application. Infix application requires ASCII whitespace on both sides of a symbolic operator: write `left >>> right`, never `left>>>right`, `left >>>right`, or `(left)>>> right`. Spaces, tabs, and line breaks are separators; delimiters are not. A line may continue when a newline follows the operator (`left >>>` with `right` on the next line), while an operator at the start of the next line begins a new expression and is rejected. A `//` comment does not replace the required whitespace: write a space before the comment in `left >>> // explanation`. Alphabetic infix names use the same expression-separated position (`1 add 2`) without a separate symbolic-spacing check. This rule does not affect prefix calls such as `(>>>)(left, right)`, qualified calls such as <code>m.`>>>`(left, right)</code>, `->` in types, lambda delimiters, or signed numeric literals.
