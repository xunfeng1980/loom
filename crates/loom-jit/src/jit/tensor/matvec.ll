; A is a row-major tile of 1..32 rows. B is the shared vector of width n.
  %pr = getelementptr ptr, ptr %args, i64 6
  %rp = load ptr, ptr %pr
  %rows = load i64, ptr %rp
  br label %matrix
matrix:
  %i = phi i64 [0, %entry], [%next, %matrix]
  %base = mul i64 %i, %n
  %row = getelementptr double, ptr %a, i64 %base
  %dot = call double @dot(ptr %row, ptr %b, i64 %n)
  %dst = getelementptr double, ptr %out, i64 %i
  store double %dot, ptr %dst
  %next = add i64 %i, 1
  %done = icmp eq i64 %next, %rows
  br i1 %done, label %exit, label %matrix
exit:
