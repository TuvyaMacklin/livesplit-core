(module
  (import "env" "timer_start" (func $start))
  (memory (export "memory") 1)
  (func (export "update") (call $start))
)
