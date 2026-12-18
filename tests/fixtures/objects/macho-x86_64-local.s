	.section	__TEXT,__text,regular,pure_instructions
	.globl	_f
_f:
	leaq	Lconst+8(%rip), %rax
	retq
	.section	__DATA,__const
Lconst:
	.quad	0
	.globl	_second
_second:
	.quad	_malloc
	.globl	_table
_table:
	.long	Lconst+8
	.long	1
.subsections_via_symbols
