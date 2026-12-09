; Bare call:  foo()
(call_expression
  function: (identifier) @ref.call)

; Member call:  <recv>.foo()  — capture receiver + method name. A `#private`
; method is a different node kind with the same role; leaving it out gave
; `this.#retry()` no edge at all (#173).
(call_expression
  function: (member_expression
    object: (_) @ref.recv
    property: [(property_identifier) (private_property_identifier)] @ref.member))
