; Bare call:  foo()
(call
  function: (identifier) @ref.call)

; Attribute call:  recv.foo()  — receiver plus the attribute being called
(call
  function: (attribute
    object: (_) @ref.recv
    attribute: (identifier) @ref.member))

; A function passed as a value:  d.addCallback(self._onsuccess)  /  sorted(xs, key=norm)
;
; Whoever receives it calls it, so a change to it reaches this site. Resolved like
; a call and linked as a reference; only a function or method can be the target (#176).
(argument_list
  (identifier) @ref.call @ref.value)

(argument_list
  (attribute
    object: (_) @ref.recv
    attribute: (identifier) @ref.member) @ref.value)

(keyword_argument
  value: (identifier) @ref.call @ref.value)

(keyword_argument
  value: (attribute
    object: (_) @ref.recv
    attribute: (identifier) @ref.member) @ref.value)
