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

; Member call:  <recv>.foo()  — capture receiver + method name. A `#private`
; method is a different node kind with the same role; leaving it out gave
; `this.#retry()` no edge at all (#173).
(call_expression
  function: (member_expression
    object: (_) @ref.recv
    property: [(property_identifier) (private_property_identifier)] @ref.member))
