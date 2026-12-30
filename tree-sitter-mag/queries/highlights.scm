(comment) @comment
[(string) (raw_string)] @string
(escape_sequence) @string.escape
(integer) @number
(float) @number.float
(boolean) @boolean
"nil" @constant.builtin

["import" "as"] @keyword.import
["type" "alias" "newtype"] @keyword.type
["if" "then" "else" "match" "case"] @keyword.conditional
"fn" @keyword.function
["let" "infixl" "infixr" "infix" "fixity" "left" "right" "none"] @keyword

["." "," ":"] @punctuation.delimiter
["(" ")" "[" "]" "{" "}" "<" ">"] @punctuation.bracket
["=" "|" "->" "=>" (operator)] @operator

[(identifier) (quoted_identifier)] @variable
(binary_expression operator: (_) @operator)
(fixity_declaration (identifier) @operator)
(import_declaration (identifier) @module)
(type_declaration name: (_) @type)
(alias_declaration name: (_) @type)
(type_name [(identifier) (quoted_identifier)] @type)
(type_parameters (identifier) @type.parameter)
(variant name: (_) @constructor)
(pattern (identifier) @constructor)
(pattern "_" @keyword)
(pattern binding: (_) @variable.parameter)
(lambda [(identifier) (quoted_identifier)] @variable.parameter)
(tuple_parameter [(identifier) (quoted_identifier)] @variable.parameter)
(type_field name: (_) @property)
(field name: (_) @property)
(field_access name: (_) @property)
(record name: (identifier) @type)
(let_declaration name: [(identifier) (quoted_identifier)] @function value: (lambda))
(call function: (identifier) @function.call)
(call function: (field_access name: (identifier) @function.call))

; A dotted name can refer to a field or a constructor. Follow MAG's
; capitalized constructor convention where only the checker can tell.
((field_access . (identifier) @type)
 (#match? @type "^[A-Z]"))
((field_access name: (identifier) @constructor)
 (#match? @constructor "^[A-Z]"))
