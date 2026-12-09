; Bare call:  foo()
(call_expression
  function: (identifier) @ref.call)

; A function passed as a value:  register(handler)  /  on("x", this.handle)
;
; Not a call here, but whoever receives it will call it, so a change to it reaches
; this site. Resolved like a call and linked as a reference; only a function or
; method can be the target (#176).
(arguments
  (identifier) @ref.call @ref.value)

(arguments
  (member_expression
    object: (_) @ref.recv
    property: [(property_identifier) (private_property_identifier)] @ref.member) @ref.value)

; Member call:  <recv>.foo()  — capture receiver + method name
(call_expression
  function: (member_expression
    object: (_) @ref.recv
    property: (property_identifier) @ref.member))
