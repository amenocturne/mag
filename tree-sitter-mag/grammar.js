// Syntax for highlighting MAG. The compiler (src/syntax in MAG) resolves
// imports, constructor names and user-declared operator precedence.
const commaList = rule => optional(seq(rule, repeat(seq(',', rule)), optional(',')))
// Require the comma even for singleton patterns, keeping (op) a binding name.
const tuplePattern = item => seq('(', item, ',', commaList(item), ')')
const fields = ($, rule) => seq('{', repeat(seq(rule, optional(choice($._newline, ',')))), '}')

module.exports = grammar({
  name: 'mag',
  extras: $ => [/\s/, $.comment],
  word: $ => $.identifier,

  rules: {
    source_file: $ => repeat(choice(
      $.import_declaration, $.type_declaration, $.alias_declaration,
      $.fixity_declaration, $.let_declaration, $._expression, $._newline,
    )),

    // At a statement boundary, don't read the next line's first word
    // as an infix function. Inside a call, newlines are just whitespace.
    _newline: _ => token(prec(2, '\n')),
    comment: _ => token(prec(1, /\/\/[^\n]*/)),
    identifier: _ => /[a-zA-Z_][a-zA-Z_0-9']*/,
    quoted_identifier: _ => /`[^`\n]+`/,
    _name: $ => choice($.identifier, $.quoted_identifier),
    operator: _ => /[!#$%&*+\-\/<=>?@\\^|~]+/,
    _binding: $ => choice($._name, $.operator, seq('(', choice($._name, $.operator), ')')),

    import_declaration: $ => seq('import', $._name, repeat(seq('.', $._name)), optional(choice(
      seq('as', $._name),
      seq('.', '{', commaList($.selector), '}'),
    ))),
    selector: $ => seq(choice($._name, $.operator), optional(seq('as', $._binding))),
    fixity_declaration: $ => seq(
      choice('infixl', 'infixr', 'infix', seq('fixity', choice('left', 'right', 'none'))),
      $.integer, $._binding, repeat(seq(',', $._binding)),
    ),

    type_declaration: $ => prec.right(seq(
      'type', field('name', $._name), optional($.type_parameters),
      choice(
        seq(optional('='), $.record_type),
        seq('=', optional('|'), $.variant, repeat(choice($._newline, seq('|', $.variant)))),
      ),
    )),
    variant: $ => prec.right(seq(field('name', $._name), optional(choice($.type_list, $.record_type)))),
    record_type: $ => fields($, $.type_field),
    type_field: $ => seq(field('name', $._name), ':', $._type),
    alias_declaration: $ => seq(
      choice('alias', 'newtype'), field('name', $._name), optional($.type_parameters), '=', $._type,
    ),
    type_parameters: $ => seq('<', commaList($._name), '>'),
    type_arguments: $ => seq('<', commaList($._type), '>'),
    type_list: $ => seq('(', commaList($._type), ')'),
    _type: $ => choice($.type_name, $.type_list, $.function_type),
    type_name: $ => prec.right(seq($._name, repeat(seq('.', $._name)), optional($.type_arguments))),
    function_type: $ => prec.right(seq(choice(seq('fn', $.type_list), $.type_list, $.type_name), '->', $._type)),

    tuple_binding: $ => tuplePattern(choice($._name, $.tuple_binding)),
    let_declaration: $ => seq('let', choice(
      seq(field('name', $._binding), optional($.type_parameters)),
      field('pattern', $.tuple_binding),
    ),
      optional(seq(':', $._type)), '=', field('value', $._expression)),
    _expression: $ => choice(
      $._atom, $.binary_expression, $.call, $.record, $.field_access, $.ascription,
      $.lambda, $.if_expression, $.match_expression,
    ),
    _atom: $ => choice(
      $._name, $.string, $.raw_string, $.integer, $.float, $.boolean, 'nil',
      $.list, $.parentheses, $.block, $.operator,
    ),
    list: $ => seq('[', commaList($._expression), ']'),
    parentheses: $ => seq('(', commaList($._expression), ')'),
    block: $ => seq('{', repeat(choice($.let_declaration, $._expression, $._newline)), '}'),
    _parameter: $ => choice($._name, $.tuple_parameter),
    tuple_parameter: $ => tuplePattern($._parameter),
    lambda: $ => prec.right(seq('|', commaList($._parameter), '|', '=>', $._expression)),
    if_expression: $ => prec.right(seq('if', $._expression, 'then', $._expression, 'else', $._expression)),
    match_expression: $ => seq('match', $._expression, '{', repeat1(seq($.case, optional(','))), '}'),
    case: $ => seq('case', $.pattern, '=>', $._expression),
    pattern: $ => choice('_', seq(
      $._name, repeat(seq('.', $._name)), optional(seq('(', field('binding', $._name), ')')),
    )),

    binary_expression: $ => prec.left(1, seq(
      $._expression, field('operator', choice($.operator, $._name)), $._expression,
    )),
    ascription: $ => prec(2, seq($._expression, ':', $._type)),
    field_access: $ => prec.left(3, seq($._expression, optional($.type_arguments), '.', field('name', $._name))),
    call: $ => prec.left(3, seq(field('function', $._expression), optional($.type_arguments),
      '(', commaList(choice($.field, $._expression)), ')')),
    record: $ => prec.left(3, seq(field('name', $._expression), optional($.type_arguments), fields($, $.field))),
    field: $ => prec(2, seq(field('name', $._name), ':', $._expression)),

    boolean: _ => choice('true', 'false'),
    integer: _ => /-?[0-9]+/,
    float: _ => /-?[0-9]+\.[0-9]+/,
    string: $ => seq('"', repeat(choice(token.immediate(prec(2, /[^"\\\n]+/)), $.escape_sequence)), '"'),
    escape_sequence: _ => token.immediate(/\\[nt\\"]/),
    raw_string: _ => seq('"""',
      repeat(choice(token.immediate(prec(2, /[^"]+/)), token.immediate('"'))),
      token.immediate('"""')),
  },
})
