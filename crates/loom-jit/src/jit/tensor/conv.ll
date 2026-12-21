%offset = sub i64 4, %n
  %w = getelementptr double, ptr %a, i64 %offset
  %v = call double @dot(ptr %w, ptr %b, i64 %n)
  %s = call double @sigmoid(ptr %exp, double %v)
  %y = fmul double %v, %s
  store double %y, ptr %out
