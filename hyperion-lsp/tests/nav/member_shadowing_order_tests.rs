// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Lookup order for unqualified member names: the current class's own
//! declarations shadow the superclass's, and members a class inherits shadow
//! same-named members of lexically enclosing classes (JLS §6.4.1, §15.12.1).

lsp_test_suite! {
    name: "Member Shadowing Order",

    test unqualified_field_prefers_current_class {
        files: {
            "com/example/Parent.java" => r"
                package com.example;
                public class Parent { protected int value = 1; }
            ",
            "com/example/Child.java" => r"
                package com.example;
                public class Child extends Parent {
                    private int <def>value = 2;
                    int read() { return val<|>ue; }
                }
            "
        },
        nav: "com/example/Child.java", "<|>" => "<def>"
    }

    test unqualified_method_prefers_current_class {
        files: {
            "com/example/Parent.java" => r"
                package com.example;
                public class Parent { protected void run() {} }
            ",
            "com/example/Child.java" => r"
                package com.example;
                public class Child extends Parent {
                    @Override protected void <def>run() {}
                    void go() { ru<|>n(); }
                }
            "
        },
        nav: "com/example/Child.java", "<|>" => "<def>"
    }

    test unqualified_method_with_args_prefers_current_class {
        files: {
            "com/example/Parent.java" => r"
                package com.example;
                public class Parent { protected int add(int a, int b) { return a + b; } }
            ",
            "com/example/Child.java" => r"
                package com.example;
                public class Child extends Parent {
                    @Override protected int <def>add(int a, int b) { return a - b; }
                    int go() { return ad<|>d(1, 2); }
                }
            "
        },
        nav: "com/example/Child.java", "<|>" => "<def>"
    }

    test inherited_field_shadows_enclosing_class_field {
        files: {
            "com/example/Base.java" => r"
                package com.example;
                public class Base { protected int value = 1; }
            ",
            "com/example/Outer.java" => r"
                package com.example;
                public class Outer {
                    int value = 2;
                    class Inner extends Base {
                        int read() { return val<|>ue; }
                    }
                }
            "
        },
        nav: "com/example/Outer.java", "<|>" => "Base.java"
    }

    test inherited_method_shadows_enclosing_class_method {
        files: {
            "com/example/Base.java" => r"
                package com.example;
                public class Base { protected void run() {} }
            ",
            "com/example/Outer.java" => r"
                package com.example;
                public class Outer {
                    void run() {}
                    class Inner extends Base {
                        void go() { ru<|>n(); }
                    }
                }
            "
        },
        nav: "com/example/Outer.java", "<|>" => "Base.java"
    }

    test kotlin_unqualified_property_prefers_current_class {
        files: {
            "com/example/Parent.kt" => r"
                package com.example
                open class Parent { open val value: Int = 1 }
            ",
            "com/example/Child.kt" => r"
                package com.example
                class Child : Parent() {
                    override val <def>value: Int = 2
                    fun read(): Int = val<|>ue
                }
            "
        },
        nav: "com/example/Child.kt", "<|>" => "<def>"
    }

    test kotlin_unqualified_function_prefers_current_class {
        files: {
            "com/example/Parent.kt" => r"
                package com.example
                open class Parent { open fun run() {} }
            ",
            "com/example/Child.kt" => r"
                package com.example
                class Child : Parent() {
                    override fun <def>run() {}
                    fun go() { ru<|>n() }
                }
            "
        },
        nav: "com/example/Child.kt", "<|>" => "<def>"
    }

    test kotlin_inherited_function_shadows_outer_class_function {
        files: {
            "com/example/Base.kt" => r"
                package com.example
                open class Base { fun run() {} }
            ",
            "com/example/Outer.kt" => r"
                package com.example
                class Outer {
                    fun run() {}
                    inner class Inner : Base() {
                        fun go() { ru<|>n() }
                    }
                }
            "
        },
        nav: "com/example/Outer.kt", "<|>" => "Base.kt"
    }

    test kotlin_inherited_property_shadows_outer_class_property {
        files: {
            "com/example/Base.kt" => r"
                package com.example
                open class Base { val value: Int = 1 }
            ",
            "com/example/Outer.kt" => r"
                package com.example
                class Outer {
                    val value: Int = 2
                    inner class Inner : Base() {
                        fun read(): Int = val<|>ue
                    }
                }
            "
        },
        nav: "com/example/Outer.kt", "<|>" => "Base.kt"
    }
    test private_superclass_field_does_not_shadow_enclosing_field {
        files: {
            "com/example/Base.java" => r"
                package com.example;
                public class Base { private int value = 1; }
            ",
            "com/example/Outer.java" => r"
                package com.example;
                public class Outer {
                    int <def>value = 2;
                    class Inner extends Base {
                        int read() { return val<|>ue; }
                    }
                }
            "
        },
        nav: "com/example/Outer.java", "<|>" => "<def>"
    }

    test inner_class_own_field_shadows_inherited_and_enclosing {
        files: {
            "com/example/Base.java" => r"
                package com.example;
                public class Base { protected int value = 1; }
            ",
            "com/example/Outer.java" => r"
                package com.example;
                public class Outer {
                    int value = 2;
                    class Inner extends Base {
                        int <def>value = 3;
                        int read() { return val<|>ue; }
                    }
                }
            "
        },
        nav: "com/example/Outer.java", "<|>" => "<def>"
    }

    test local_variable_shadows_inherited_field_in_inner_class {
        files: {
            "com/example/Base.java" => r"
                package com.example;
                public class Base { protected int value = 1; }
            ",
            "com/example/Outer.java" => r"
                package com.example;
                public class Outer {
                    int value = 2;
                    class Inner extends Base {
                        int read() {
                            int <def>value = 3;
                            return val<|>ue;
                        }
                    }
                }
            "
        },
        nav: "com/example/Outer.java", "<|>" => "<def>"
    }

    test kotlin_local_shadows_inherited_property_in_inner_class {
        files: {
            "com/example/Base.kt" => r"
                package com.example
                open class Base { val value: Int = 1 }
            ",
            "com/example/Outer.kt" => r"
                package com.example
                class Outer {
                    val value: Int = 2
                    inner class Inner : Base() {
                        fun read(): Int {
                            val <def>value = 3
                            return val<|>ue
                        }
                    }
                }
            "
        },
        nav: "com/example/Outer.kt", "<|>" => "<def>"
    }
}
