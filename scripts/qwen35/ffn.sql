-- Residual after attention, pre-norm SwiGLU, then the FFN residual.
SET VARIABLE mid=add_(var_('x'),var_('attn'));
SET VARIABLE g=vector_('post_attention_layernorm');
SET VARIABLE normalized=norm_(var_('mid'),var_('g'));
SET VARIABLE gate=mv('mlp.gate_proj',var_('normalized'));
SET VARIABLE up=mv('mlp.up_proj',var_('normalized'));
SET VARIABLE hidden=list_transform(var_('gate'),lambda a_,j_: gated(var_('up')[j_],a_,sigmoid_(a_)));
SET VARIABLE down=mv('mlp.down_proj',var_('hidden'));
SET VARIABLE x=add_(var_('mid'),var_('down'));
