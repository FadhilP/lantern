(class_declaration
  name: (identifier) @name) @definition.class

(method_declaration
  name: (identifier) @name) @definition.method

(method_invocation
  name: (identifier) @name
  arguments: (argument_list) @reference.call)

(interface_declaration
  name: (identifier) @name) @definition.interface

(type_list
  (type_identifier) @name) @reference.implementation

(object_creation_expression
  type: (type_identifier) @name) @reference.class

(superclass (type_identifier) @name) @reference.implementation

; Lantern additions
(enum_declaration name: (identifier) @name) @definition.class
(enum_constant name: (identifier) @name) @definition.constant
(record_declaration name: (identifier) @name) @definition.class
(annotation_type_declaration name: (identifier) @name) @definition.interface
(annotation_type_element_declaration name: (identifier) @name) @definition.method
(constructor_declaration name: (identifier) @name) @definition.method
(compact_constructor_declaration name: (identifier) @name) @definition.method
; Only `static final` fields: an injected `orderService` field would rank before `OrderServiceImpl`.
; Each declarator is tagged on its own, so `int A, B;` does not nest `B` in `A`.
(field_declaration
  (modifiers) @modifiers
  declarator: (variable_declarator name: (identifier) @name) @definition.constant
  (#match? @modifiers "\\bstatic\\b")
  (#match? @modifiers "\\bfinal\\b"))
(constant_declaration declarator: (variable_declarator name: (identifier) @name) @definition.constant)

; A name passed, stored, compared, or returned as a value. extract.rs drops the names of
; parameters and locals (`@local`).
(argument_list (identifier) @name @reference.value)
(variable_declarator value: (identifier) @name @reference.value)
(assignment_expression right: (identifier) @name @reference.value)
(return_statement (identifier) @name @reference.value)
(binary_expression left: (identifier) @name @reference.value)
(binary_expression right: (identifier) @name @reference.value)
(ternary_expression consequence: (identifier) @name @reference.value)
(ternary_expression alternative: (identifier) @name @reference.value)
(switch_label (identifier) @name @reference.value)
(element_value_pair value: (identifier) @name @reference.value)
(annotation_argument_list (identifier) @name @reference.value)
(array_initializer (identifier) @name @reference.value)
; `GlobalConfigConstant.KEY`, `Status.ACTIVE`: a field of a type
((field_access object: (identifier) @_type field: (identifier) @name @reference.value)
  (#match? @_type "^[A-Z]"))
; `Mapper::toDto` and `this::handle` pass a method as a value
(method_reference (identifier) @name @reference.value .)

(formal_parameter name: (identifier) @name @local)
(spread_parameter (variable_declarator name: (identifier) @name @local))
(catch_formal_parameter name: (identifier) @name @local)
(local_variable_declaration declarator: (variable_declarator name: (identifier) @name @local))
(enhanced_for_statement name: (identifier) @name @local)
(lambda_expression parameters: (identifier) @name @local)
(inferred_parameters (identifier) @name @local)
(resource name: (identifier) @name @local)
