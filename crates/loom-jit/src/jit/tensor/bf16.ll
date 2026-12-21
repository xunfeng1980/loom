; Round a bounded finite FP32 operand to BF16, ties to even. The upper
; half then represents the BF16 operand exactly in an FP32 register.
  %bits_TAG = bitcast <4 x float> %TAG to <4 x i32>
  %upper_TAG = lshr <4 x i32> %bits_TAG, <i32 16,i32 16,i32 16,i32 16>
  %lsb_TAG = and <4 x i32> %upper_TAG, <i32 1,i32 1,i32 1,i32 1>
  %bias_TAG = add <4 x i32> %lsb_TAG, <i32 32767,i32 32767,i32 32767,i32 32767>
  %biased_TAG = add <4 x i32> %bits_TAG, %bias_TAG
  %rounded_TAG = and <4 x i32> %biased_TAG, <i32 -65536,i32 -65536,i32 -65536,i32 -65536>
  %bf_TAG = bitcast <4 x i32> %rounded_TAG to <4 x float>
