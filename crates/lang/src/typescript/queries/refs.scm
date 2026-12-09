; Bare call:  foo()
(call_expression
  function: (identifier) @ref.call)

; Construction:  new Foo()  /  new ns.Foo()
;
; Building an instance runs the class's code as surely as a call does; without
; these, `new Ky()` left the class and its constructor with no caller (#175).
(new_expression
  constructor: (identifier) @ref.call)

(new_expression
  constructor: (member_expression
    object: (_) @ref.recv
    property: (property_identifier) @ref.member))

; Member call:  <recv>.foo()  — capture receiver + method name
(call_expression
  function: (member_expression
    object: (_) @ref.recv
    property: (property_identifier) @ref.member))
