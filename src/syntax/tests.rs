use super::lexer::{Lexer, TokenKind};
use super::*;

fn parse(text: &str) -> Result<authored::Module, MagError> {
    parse_source(
        &SourceSnapshot::named("surface.mag", text),
        None,
        SourceRole::Entry,
    )
}

#[test]
fn lowers_imports_types_calls_and_constructors() {
    let module = parse(
        r#"
            import example.graph.{edge, identity as id}
            import support.{}
            import example.node.{}
            type Score { label: String, accepted: Bool }
            type Decision = Accepted(Score) | Rejected {score: Score, reason: String}
            let score: Score = Score { label: "ok", accepted: true }
            let decision: Decision = Decision.Accepted(score)
            let result = edge(id("x"), example.node.output("y"))
        "#,
    )
    .unwrap();
    assert!(
        matches!(&module.forms[0], authored::Form::Import(value) if value.module == "example.graph")
    );
    assert!(matches!(&module.forms[1], authored::Form::Import(value) if value.module == "support"));
    assert!(module.forms.iter().any(
        |form| matches!(form, authored::Form::Import(value) if value.module == "example.node")
    ));
    assert!(module.forms.iter().any(
        |form| matches!(form, authored::Form::Type(value) if value.name == "Decision.Rejected")
    ));
    let authored::Form::Block(authored::BlockItem::Let { value, .. }) =
        module.forms.last().unwrap()
    else {
        panic!("let")
    };
    let authored::Expr::Call { callee, .. } = value else {
        panic!("call")
    };
    assert!(matches!(callee.as_ref(), authored::Expr::Name(name) if name == "edge"));
}

fn last_let_value(module: &authored::Module) -> &authored::Expr {
    let authored::Form::Block(authored::BlockItem::Let { value, .. }) =
        module.forms.last().unwrap()
    else {
        panic!("let binding")
    };
    value
}

#[test]
fn explicit_owner_arguments_select_a_construction() {
    let module = parse(
        "type Option<T> = Some(T) | None
let value = Option<Int>.Some(1)
",
    )
    .unwrap();
    let authored::Expr::Construct {
        owner,
        constructor,
        arguments,
    } = last_let_value(&module)
    else {
        panic!("constructor")
    };
    assert!(
        matches!(owner, authored::Type::Apply { constructor, arguments } if constructor == "Option" && arguments == &[authored::Type::Name("Int".into())])
    );
    assert_eq!(constructor, "Some");
    assert_eq!(
        arguments,
        &authored::ConstructorArguments::Positional(vec![authored::Expr::Int(1)])
    );
}

#[test]
fn dotted_calls_stay_calls_for_the_checker_to_resolve() {
    // The parser has no constructor table: a local type's constructor, an
    // imported one and a qualified function all lower to the same call.
    let module = parse(
        "import support.{Imported}
type Local = On(Int)
let a = Local.On(1)
let b = Imported.On(1)
let c = On(1)
",
    )
    .unwrap();
    let callees = module
        .forms
        .iter()
        .filter_map(|form| match form {
            authored::Form::Block(authored::BlockItem::Let {
                value: authored::Expr::Call { callee, .. },
                ..
            }) => match callee.as_ref() {
                authored::Expr::Name(name) => Some(name.to_string()),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(callees, ["Local.On", "Imported.On", "On"]);
}

#[test]
fn labelled_arguments_select_a_construction() {
    let module = parse("let value = support.Outcome.Error(message: \"failed\")\n").unwrap();
    let authored::Expr::Construct {
        owner,
        constructor,
        arguments,
    } = last_let_value(&module)
    else {
        panic!("constructor")
    };
    assert!(matches!(owner, authored::Type::Name(name) if name == "support.Outcome"));
    assert_eq!(constructor, "Error");
    assert!(matches!(
        arguments,
        authored::ConstructorArguments::Named(fields) if fields.len() == 1 && fields[0].0 == "message"
    ));
    assert!(parse("let value = plain(message: 1)\n").is_err());
    assert!(parse("let value = Owner.Mixed(1, message: 2)\n").is_err());
}

#[test]
fn named_is_an_ordinary_identifier() {
    let module = parse("let value = named(1, 2, 3)\n").unwrap();
    assert!(matches!(
        last_let_value(&module),
        authored::Expr::Call { callee, args, .. }
            if matches!(callee.as_ref(), authored::Expr::Name(name) if name == "named") && args.len() == 3
    ));
}

#[test]
fn preserves_nary_calls_and_lowers_infix_to_binary_calls() {
    let module = parse("fixity right 5 ++\nlet x = f(a, b, c)\nlet y = a ++ b ++ c\n").unwrap();
    let authored::Form::Block(authored::BlockItem::Let {
        value: authored::Expr::Call { args, .. },
        ..
    }) = &module.forms[0]
    else {
        panic!("nary call")
    };
    assert_eq!(args.len(), 3);

    let authored::Form::Block(authored::BlockItem::Let {
        value: authored::Expr::Call { callee, args, .. },
        ..
    }) = &module.forms[1]
    else {
        panic!("infix")
    };
    assert!(matches!(callee.as_ref(), authored::Expr::Name(name) if name == "++"));
    assert!(
        matches!(args.as_slice(), [authored::Expr::Name(name), authored::Expr::Call { .. }] if name == "a")
    );
    let authored::Expr::Call {
        callee: nested_callee,
        args: nested_args,
        ..
    } = &args[1]
    else {
        panic!("right-associated infix call")
    };
    assert!(matches!(nested_callee.as_ref(), authored::Expr::Name(name) if name == "++"));
    assert!(
        matches!(nested_args.as_slice(), [authored::Expr::Name(left), authored::Expr::Name(right)] if left == "b" && right == "c")
    );
}

#[test]
fn complete_let_type_supplies_lambda_annotations() {
    let module = parse("let f: fn(Int, String) -> Bool = |number, text| => true\n").unwrap();
    let authored::Form::Block(authored::BlockItem::Let {
        value: authored::Expr::Annotate { value, .. },
        ..
    }) = &module.forms[0]
    else {
        panic!("ascribed let")
    };
    let authored::Expr::Function(function) = value.as_ref() else {
        panic!("function")
    };
    assert_eq!(function.params[0].ty, authored::Type::Name("Int".into()));
    assert_eq!(function.result, authored::Type::Name("Bool".into()));
}

#[test]
fn a_lambda_without_a_written_let_type_leaves_its_types_to_the_checker() {
    for source in [
        "let f = |value| => value\n",
        "let f = (|value| => value): Int -> Int\n",
        "let f: Handler = |value| => value\n",
        "let f = apply(|value| => value)\n",
    ] {
        let module = parse(source).unwrap();
        let lambda = match last_let_value(&module) {
            authored::Expr::Ascribe { value, .. } | authored::Expr::Annotate { value, .. } => {
                value.as_ref()
            }
            authored::Expr::Call { args, .. } => &args[0],
            value => value,
        };
        let authored::Expr::Lambda(lambda) = lambda else {
            panic!("{source}: expected a lambda, got {lambda:?}")
        };
        let span = lambda.params[0].span;
        assert_eq!(
            lambda.params[0].pattern,
            authored::BindingPattern::Name("value".into())
        );
        assert_eq!(&source[span.start..span.end], "value");
    }
}

#[test]
fn tuple_argument_and_nary_function_types_remain_distinct() {
    let module = parse(
        "let tupled: (Int, String) -> Bool = |pair| => true\nlet nary: fn(Int, String) -> Bool = |number, text| => true\n",
    )
    .unwrap();
    let authored::Form::Block(authored::BlockItem::Let {
        value: authored::Expr::Annotate { target: tupled, .. },
        ..
    }) = &module.forms[0]
    else {
        panic!("tuple function")
    };
    let authored::Form::Block(authored::BlockItem::Let {
        value: authored::Expr::Annotate { target: nary, .. },
        ..
    }) = &module.forms[1]
    else {
        panic!("nary function")
    };
    assert_ne!(tupled, nary);
    assert!(
        matches!(tupled, authored::Type::Function { params, .. } if matches!(params.as_slice(), [authored::Type::Product(_)]))
    );
    assert!(matches!(nary, authored::Type::Function { params, .. } if params.len() == 2));
}

#[test]
fn tuple_list_and_grouping_have_distinct_authored_shapes() {
    let module =
        parse("let unit = ()\nlet grouped = (1)\nlet tuple = (1,)\nlet list = [1]\n").unwrap();
    let values = module
        .forms
        .iter()
        .map(|form| match form {
            authored::Form::Block(authored::BlockItem::Let { value, .. }) => value,
            _ => panic!("let"),
        })
        .collect::<Vec<_>>();
    assert!(matches!(values[0], authored::Expr::Unit));
    assert!(matches!(values[1], authored::Expr::Int(1)));
    assert!(
        matches!(values[2], authored::Expr::Ascribe { value, .. } if matches!(value.as_ref(), authored::Expr::Vector(items) if items.len() == 1))
    );
    assert!(matches!(values[3], authored::Expr::Vector(items) if items.len() == 1));
}

#[test]
fn legacy_forms_semicolons_and_leading_operator_continuations_are_rejected() {
    assert!(parse("require \"support\"\n").is_err());
    assert!(parse("let x = 1; let y = 2\n").is_err());
    assert!(parse("let x = 1\n+ 2\n").is_err());
    assert!(parse("artifact(type-tag<String>())\n").is_err());
}

#[test]
fn parenthesized_symbolic_bindings_and_fixities_use_maximal_munch() {
    let module = parse(
        "infixr 4 (>>>), (->)\nlet (>>>): fn(Int, Int) -> Int = |left, right| => left\nlet value = 1 >>> 2\n",
    )
    .unwrap();
    assert!(module.forms.iter().any(|form| matches!(form, authored::Form::Block(authored::BlockItem::Let { pattern: authored::BindingPattern::Name(name), .. }) if name == ">>>")));
}

#[test]
fn arrow_is_type_syntax_and_can_be_an_imported_term_operator() {
    let module =
        parse("import operators.{`->`}\ninfixr 4 (->)\nlet value: Result = left -> right\n")
            .unwrap();
    let authored::Form::Block(authored::BlockItem::Let {
        value: authored::Expr::Annotate { value, .. },
        ..
    }) = module.forms.last().unwrap()
    else {
        panic!("arrow infix binding")
    };
    let authored::Expr::Call { callee, args, .. } = value.as_ref() else {
        panic!("arrow infix application")
    };
    assert!(matches!(callee.as_ref(), authored::Expr::Name(name) if name == "->"));
    assert_eq!(args.len(), 2);
    assert!(parse("let f: Int -> Int = |value| => value\n").is_ok());
    assert!(parse("let arrow = (->)\n").is_ok());
}

#[test]
fn lexical_binders_win_over_import_aliases_and_named_calls_do_not_erase_labels() {
    let module =
        parse("import support.{value as imported}\nlet f: Int -> Int = |imported| => imported\n")
            .unwrap();
    let authored::Form::Block(authored::BlockItem::Let {
        value: authored::Expr::Annotate { value, .. },
        ..
    }) = module.forms.last().unwrap()
    else {
        panic!("function")
    };
    let authored::Expr::Function(function) = value.as_ref() else {
        panic!("function")
    };
    assert!(
        matches!(&function.body[0], authored::BlockItem::Expr(authored::Expr::Name(name)) if name == "imported")
    );
    assert!(parse("let x = f(right: 1, left: 2)\n").is_err());
}

#[test]
fn conflicting_same_precedence_fixities_are_rejected() {
    let error = parse("infixl 5 +\ninfixr 5 *\nlet x = a + b * c\n").unwrap_err();
    let MagError::Syntax(diagnostic) = error else {
        panic!("syntax diagnostic")
    };
    assert_eq!(diagnostic.code, "MAG2010");
    assert!(diagnostic.related.is_some());
}

#[test]
fn lexer_keeps_symbolic_operator_boundaries_for_spacing_diagnostics() {
    let source = SourceSnapshot::named("surface.mag", "1+2 3 + 4");
    let tokens = Lexer::new(&source).tokenize().unwrap();
    let operators = tokens
        .iter()
        .filter(|token| matches!(&token.kind, TokenKind::Operator(name) if name == "+"))
        .map(|token| token.span)
        .collect::<Vec<_>>();
    assert_eq!(operators, [ByteSpan::new(1, 2), ByteSpan::new(6, 7)]);
}

#[test]
fn lexes_raw_strings_signed_numbers_comments_and_newlines() {
    let module =
        parse("// comment\nlet a = -12\nlet b = -2.5\nlet s = \"\"\"x\\ny\"\"\"\n").unwrap();
    assert_eq!(module.forms.len(), 3);
    assert!(matches!(
        &module.forms[0],
        authored::Form::Block(authored::BlockItem::Let {
            value: authored::Expr::Int(-12),
            ..
        })
    ));
    assert!(
        matches!(&module.forms[1], authored::Form::Block(authored::BlockItem::Let { value: authored::Expr::Float(value), .. }) if *value == -2.5)
    );
}

#[test]
fn string_failures_point_at_the_string_or_the_escape() {
    for (literal, message, span) in [
        (
            r#""x\q""#,
            r"unsupported string escape \q",
            ByteSpan::new(2, 4),
        ),
        ("\"λ", "unterminated string", ByteSpan::new(0, 3)),
        (
            r#""""never closed"#,
            "unterminated raw string",
            ByteSpan::new(0, 15),
        ),
    ] {
        let source = SourceSnapshot::named("surface.mag", literal);
        let MagError::Syntax(diagnostic) = Lexer::new(&source).tokenize().unwrap_err() else {
            panic!("expected syntax diagnostic for {literal:?}")
        };
        assert_eq!(diagnostic.message, message);
        assert_eq!(diagnostic.span, span, "{literal}");
    }
}

#[test]
fn symbolic_infix_operators_require_whitespace_on_both_sides() {
    for (source, side, column) in [
        ("let value = 1- 2\n", "before", 14),
        ("let value = 1 -2\n", "after", 15),
        ("let value = 1-2\n", "before and after", 14),
        ("let value = (1)+ 2\n", "before", 16),
        ("let value = 1 +(2)\n", "after", 15),
    ] {
        let MagError::Syntax(diagnostic) = parse(source).unwrap_err() else {
            panic!("expected syntax diagnostic for {source:?}")
        };
        assert_eq!(diagnostic.code, "MAG2012");
        assert!(diagnostic.message.contains(side), "{}", diagnostic.message);
        assert!(diagnostic.message.contains("spaces on both sides"));
        assert_eq!(diagnostic.location.start.column, column);
        assert_eq!(diagnostic.span.end - diagnostic.span.start, 1);
    }
}

#[test]
fn infix_spacing_accepts_horizontal_and_trailing_operator_newline_separation() {
    assert!(parse("let value = 1 - -2\n").is_ok());
    assert!(parse("let value = f(-2)\n").is_ok());
    assert!(parse("let value = 1 +\n  2\n").is_ok());
    assert!(parse("let value = 1 + // right operand follows the comment\n  2\n").is_ok());
    assert!(parse("let value = 1\n  + 2\n").is_err());
    assert!(parse("let value = 1 +// comment\n  2\n").is_err());
}

#[test]
fn authored_name_paths_preserve_quoted_punctuation_as_one_segment() {
    let module = parse("let value = tools.deep.`call.with.dots`<String>(\"ok\")\n").unwrap();
    let authored::Form::Block(authored::BlockItem::Let { value, .. }) = &module.forms[0] else {
        panic!("let")
    };
    let authored::Expr::Call {
        callee, type_args, ..
    } = value
    else {
        panic!("call")
    };
    let authored::Expr::Name(path) = callee.as_ref() else {
        panic!("name path")
    };
    assert_eq!(path.segments(), ["tools", "deep", "call.with.dots"]);
    assert_eq!(type_args.as_ref().map(Vec::len), Some(1));
}

#[test]
fn alphabetic_infix_and_symbolic_prefix_forms_keep_their_meaning() {
    assert!(parse(
        "infixl 5 add\nlet add: fn(Int, Int) -> Int = |left, right| => left\nlet value = 1 add 2\n",
    )
    .is_ok());
    assert!(parse("let value = (+)(1, 2)\n").is_ok());
    assert!(parse("import example.node.{}\nlet value = example.node.`>>>`(left, right)\n").is_ok());
}

#[test]
fn function_block_peer_bindings_shadow_import_aliases_before_declaration() {
    let module = parse(
        "import support.{value}\nlet f: fn() -> Int = | | => {\n  let result = value\n  let value = 1\n  result\n}\n",
    )
    .unwrap();
    let authored::Form::Block(authored::BlockItem::Let {
        value: authored::Expr::Annotate { value, .. },
        ..
    }) = module.forms.last().unwrap()
    else {
        panic!("function")
    };
    let authored::Expr::Function(function) = value.as_ref() else {
        panic!("function")
    };
    assert!(matches!(
        &function.body[0],
        authored::BlockItem::Let {
            value: authored::Expr::Name(name),
            ..
        } if name == "value"
    ));
}

#[test]
fn tuples_defer_unknown_element_types_to_the_checker() {
    let module = parse("let pair = (Owner.On(1), 2)\nlet plain = (1, \"x\")\n").unwrap();
    assert!(matches!(
        &module.forms[0],
        authored::Form::Block(authored::BlockItem::Let {
            value: authored::Expr::Tuple(items),
            ..
        }) if items.len() == 2
    ));
    assert!(matches!(
        last_let_value(&module),
        authored::Expr::Ascribe {
            target: authored::Type::Product(items),
            ..
        } if items == &[authored::Type::Name("Int".into()), authored::Type::Name("String".into())]
    ));
}

/// One comma-separated form: the source before its opening delimiter, the
/// delimiters, two elements, and the source after its closing delimiter.
struct Sequence {
    form: &'static str,
    before: &'static str,
    open: &'static str,
    elements: [&'static str; 2],
    close: &'static str,
    after: &'static str,
}

impl Sequence {
    fn source(&self, multiline: bool, trailing_comma: bool, separator: &str) -> String {
        let [first, second] = self.elements;
        let trailing = if trailing_comma { "," } else { "" };
        let body = if multiline {
            format!("\n  {first}{separator}\n  {second}{trailing}\n")
        } else {
            format!("{first}{separator} {second}{trailing}")
        };
        format!(
            "{}{}{body}{}{}\n",
            self.before, self.open, self.close, self.after
        )
    }
}

const COMMA_ONLY_SEQUENCES: &[Sequence] = &[
    Sequence {
        form: "list literal",
        before: "let xs = ",
        open: "[",
        elements: ["\"a\"", "\"b\""],
        close: "]",
        after: "",
    },
    Sequence {
        form: "tuple",
        before: "let pair = ",
        open: "(",
        elements: ["1", "\"one\""],
        close: ")",
        after: "",
    },
    Sequence {
        form: "tuple type",
        before: "let pair: ",
        open: "(",
        elements: ["Int", "String"],
        close: ")",
        after: " = value",
    },
    Sequence {
        form: "positional call arguments",
        before: "let value = f",
        open: "(",
        elements: ["left", "right"],
        close: ")",
        after: "",
    },
    Sequence {
        form: "positional constructor arguments",
        before: "let value = Owner.Make",
        open: "(",
        elements: ["1", "2"],
        close: ")",
        after: "",
    },
    Sequence {
        form: "named constructor arguments",
        before: "let value = Owner.Make",
        open: "(",
        elements: ["left: 1", "right: 2"],
        close: ")",
        after: "",
    },
    Sequence {
        form: "constructor payload declaration",
        before: "type Shape = Rect",
        open: "(",
        elements: ["Int", "String"],
        close: ")",
        after: " | Dot",
    },
    Sequence {
        form: "function type parameters",
        before: "let f: fn",
        open: "(",
        elements: ["Int", "String"],
        close: ")",
        after: " -> Int = |number, text| => number",
    },
    Sequence {
        form: "generic parameters of a type",
        before: "type Pair",
        open: "<",
        elements: ["A", "B"],
        close: ">",
        after: " { first: A, second: B }",
    },
    Sequence {
        form: "generic parameters of a let",
        before: "let first",
        open: "<",
        elements: ["A", "B"],
        close: ">",
        after: ": fn(A, B) -> A = |left, right| => left",
    },
    Sequence {
        form: "type arguments",
        before: "let value: Map",
        open: "<",
        elements: ["String", "Int"],
        close: ">",
        after: " = other",
    },
    Sequence {
        form: "nested type arguments",
        before: "let value: List<Map",
        open: "<",
        elements: ["String", "Int"],
        close: ">",
        after: "> = other",
    },
    Sequence {
        form: "call type arguments",
        before: "let value = convert",
        open: "<",
        elements: ["Int", "_"],
        close: ">",
        after: "(1)",
    },
    Sequence {
        form: "construction type arguments",
        before: "let value = Either",
        open: "<",
        elements: ["Int", "String"],
        close: ">",
        after: ".Left(1)",
    },
    Sequence {
        form: "import selectors",
        before: "import support.",
        open: "{",
        elements: ["first", "second as other"],
        close: "}",
        after: "",
    },
    Sequence {
        form: "lambda parameters",
        before: "let f: fn(Int, Int) -> Int = ",
        open: "|",
        elements: ["left", "right"],
        close: "|",
        after: " => left",
    },
];

/// Fields and match arms also accept a line break as their separator.
const COMMA_OR_NEWLINE_SEQUENCES: &[Sequence] = &[
    Sequence {
        form: "record literal",
        before: "let point = Point ",
        open: "{",
        elements: ["x: 1", "y: 2"],
        close: "}",
        after: "",
    },
    Sequence {
        form: "generic record literal",
        before: "let pair = Pair<Int, Int> ",
        open: "{",
        elements: ["first: 1", "second: 2"],
        close: "}",
        after: "",
    },
    Sequence {
        form: "braced constructor arguments",
        before: "let value = Either<Int, Int>.Both ",
        open: "{",
        elements: ["left: 1", "right: 2"],
        close: "}",
        after: "",
    },
    Sequence {
        form: "record type declaration",
        before: "type Point ",
        open: "{",
        elements: ["x: Int", "y: Int"],
        close: "}",
        after: "",
    },
    Sequence {
        form: "inline record payload declaration",
        before: "type Shape = Rect ",
        open: "{",
        elements: ["width: Int", "height: Int"],
        close: "}",
        after: " | Dot",
    },
    Sequence {
        form: "match arms",
        before: "let value = match choice ",
        open: "{",
        elements: ["case Left(left) => left", "case Right(right) => right"],
        close: "}",
        after: "",
    },
];

fn syntax_error(source: &str) -> SyntaxDiagnostic {
    match parse(source) {
        Err(MagError::Syntax(diagnostic)) => *diagnostic,
        other => panic!("expected a syntax diagnostic for {source:?}, got {other:?}"),
    }
}

#[test]
fn a_trailing_comma_is_optional_on_one_line_or_many() {
    for sequence in COMMA_ONLY_SEQUENCES
        .iter()
        .chain(COMMA_OR_NEWLINE_SEQUENCES)
    {
        let expected = parse(&sequence.source(false, false, ","))
            .unwrap_or_else(|error| panic!("{}: {error}", sequence.form));
        for (multiline, trailing_comma) in [(false, true), (true, false), (true, true)] {
            let source = sequence.source(multiline, trailing_comma, ",");
            let module = parse(&source)
                .unwrap_or_else(|error| panic!("{} in {source:?}: {error}", sequence.form));
            assert_eq!(module, expected, "{} in {source:?}", sequence.form);
        }
    }
}

#[test]
fn the_reported_multiline_list_without_a_trailing_comma_parses() {
    let module = parse("let xs = [\n  \"a\",\n  \"b\"\n]\n").unwrap();
    assert!(matches!(
        last_let_value(&module),
        authored::Expr::Vector(items) if items.len() == 2
    ));
}

#[test]
fn a_missing_comma_between_elements_is_reported_at_the_gap() {
    for sequence in COMMA_ONLY_SEQUENCES {
        let source = sequence.source(true, false, "");
        let diagnostic = syntax_error(&source);
        assert_eq!(
            diagnostic.message,
            format!(
                "expected ',' or '{}' after {}",
                sequence.close,
                diagnostic_element(sequence)
            ),
            "{} in {source:?}",
            sequence.form
        );
        // The first element sits alone on line 2, indented by two spaces;
        // the diagnostic points just past it, not at the next line.
        assert_eq!(diagnostic.location.start.line, 2, "{}", sequence.form);
        assert_eq!(
            diagnostic.location.start.column,
            3 + sequence.elements[0].len(),
            "{}",
            sequence.form
        );
    }
}

fn diagnostic_element(sequence: &Sequence) -> &'static str {
    match sequence.form {
        "list literal" => "list element",
        "tuple" => "parenthesized expression",
        "tuple type" | "constructor payload declaration" | "function type parameters" => "type",
        "positional call arguments"
        | "positional constructor arguments"
        | "named constructor arguments" => "argument",
        "generic parameters of a type" | "generic parameters of a let" => "generic parameter",
        "type arguments"
        | "nested type arguments"
        | "call type arguments"
        | "construction type arguments" => "type argument",
        "import selectors" => "import selector",
        "lambda parameters" => "lambda parameter",
        other => panic!("no diagnostic wording for {other}"),
    }
}

#[test]
fn a_missing_comma_on_one_line_is_an_error_in_every_form() {
    for (source, message) in [
        (
            "let xs = [\"a\" \"b\"]\n",
            "expected ',' or ']' after list element",
        ),
        (
            "let pair = (1 \"one\")\n",
            "expected ',' or ')' after parenthesized expression",
        ),
        ("let value = f(1 2)\n", "expected ',' or ')' after argument"),
        (
            "let xs = [first second]\n",
            "expected ',' or ']' after list element",
        ),
        (
            "let value = f(first second)\n",
            "expected ',' or ')' after argument",
        ),
        (
            "let value: Map<String Int> = other\n",
            "expected ',' or '>' after type argument",
        ),
        (
            "type Pair<A B> { first: A }\n",
            "expected ',' or '>' after generic parameter",
        ),
        (
            "import support.{first second}\n",
            "expected ',' or '}' after import selector",
        ),
        (
            "let f: fn(Int, Int) -> Int = |left right| => left\n",
            "expected ',' or '|' after lambda parameter",
        ),
        (
            "let point = Point { x: 1 y: 2 }\n",
            "expected ',' or newline between fields",
        ),
        (
            "type Point { x: Int y: Int }\n",
            "expected ',' or newline between fields",
        ),
    ] {
        assert_eq!(syntax_error(source).message, message, "{source:?}");
    }
    assert!(parse("let value = match choice { case A => 1 case B => 2 }\n").is_err());
}

#[test]
fn fields_and_match_arms_also_separate_by_line_break() {
    for sequence in COMMA_OR_NEWLINE_SEQUENCES {
        let source = sequence.source(true, false, "");
        assert_eq!(
            parse(&source).unwrap_or_else(|error| panic!("{}: {error}", sequence.form)),
            parse(&sequence.source(false, false, ",")).unwrap(),
            "{} in {source:?}",
            sequence.form
        );
    }
}

#[test]
fn grouping_parentheses_and_empty_sequences_span_lines() {
    let module = parse("let grouped = (\n  1\n)\nlet single = (\n  1,\n)\n").unwrap();
    assert!(matches!(
        &module.forms[0],
        authored::Form::Block(authored::BlockItem::Let {
            value: authored::Expr::Int(1),
            ..
        })
    ));
    assert!(matches!(
        last_let_value(&module),
        authored::Expr::Ascribe { value, .. }
            if matches!(value.as_ref(), authored::Expr::Vector(items) if items.len() == 1)
    ));
    assert_eq!(
        parse("let empty = [\n]\nlet called = f(\n)\n").unwrap(),
        parse("let empty = []\nlet called = f()\n").unwrap()
    );
}

#[test]
fn local_fixity_applies_to_an_imported_alias() {
    let module =
        parse("import operators.{append as plus}\ninfixr 5 plus\nlet value = a plus b plus c\n")
            .unwrap();
    let authored::Form::Block(authored::BlockItem::Let { value, .. }) =
        module.forms.last().unwrap()
    else {
        panic!("value")
    };
    let authored::Expr::Call { callee, args, .. } = value else {
        panic!("right-associated call")
    };
    assert!(matches!(callee.as_ref(), authored::Expr::Name(name) if name == "plus"));
    assert!(
        matches!(args.as_slice(), [authored::Expr::Name(left), authored::Expr::Call { .. }] if left == "a")
    );
}

#[test]
fn tuple_patterns_preserve_one_initializer_and_one_argument() {
    let module =
        parse("let (x,\n(y,),): (Int, (Int,)) = pair\nlet f = |i, (x, (y,))| => y").unwrap();
    let authored::Form::Block(authored::BlockItem::Let {
        pattern,
        value:
            authored::Expr::Annotate {
                target: authored::Type::Product(types),
                ..
            },
    }) = &module.forms[0]
    else {
        panic!("annotated tuple")
    };
    assert!(matches!(&types[1], authored::Type::Product(items) if items.len() == 1));
    assert_eq!(
        module.forms[0]
            .declared_names()
            .into_iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["x", "y"]
    );
    let authored::Expr::Lambda(lambda) = last_let_value(&module) else {
        panic!("lambda")
    };
    assert_eq!(lambda.params.len(), 2);
    assert_eq!(&lambda.params[1].pattern, pattern);
    assert_eq!(lambda.names(), "i, (x, (y,))");
}

#[test]
fn duplicate_pattern_names_point_to_the_repeated_leaf() {
    for source in ["let (a, (a,)) = pair", "let f = |(a, (a,))| => a"] {
        let error = syntax_error(source);
        assert!(error.message.contains("duplicate"));
        assert_eq!(error.span.start, source.find("(a,))").unwrap() + 1);
    }
}
