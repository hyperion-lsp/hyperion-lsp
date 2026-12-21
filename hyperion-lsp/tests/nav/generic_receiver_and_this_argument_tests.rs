// Copyright 2026 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

//! Definition on a method called through a field whose type has type
//! arguments and is imported on demand (`n.kids.count()` with
//! `import com.example.model.*;`), and on a call that passes `this` as an
//! argument (JLS §15.12.1, §15.8.3: `this` has the type of the enclosing class).

lsp_test_suite! {
    name: "Generic field receivers and this arguments",

    test method_on_generic_field_of_other_object {
        files: {
            "com/example/model/Box.java" => r"
                package com.example.model;
                public class Box<T> {
                    public int <def>count() { return 0; }
                    public T first() { return null; }
                }
            ",
            "com/example/Calls.java" => r"
                package com.example;
                import com.example.model.*;

                public class Calls {
                    static class Node { Box<Node> kids; }
                    int a(Node n) { return n.kids.cou<|>nt(); }
                }
            "
        },
        nav: "com/example/Calls.java", "<|>" => "Box.java"
    }

    test method_on_generic_field_through_this {
        files: {
            "com/example/model/Box.java" => r"
                package com.example.model;
                public class Box<T> {
                    public int count() { return 0; }
                }
            ",
            "com/example/Calls.java" => r"
                package com.example;
                import com.example.model.*;

                public class Calls {
                    Box<String> names;
                    int c() { return this.names.cou<|>nt(); }
                }
            "
        },
        nav: "com/example/Calls.java", "<|>" => "Box.java"
    }

    test method_on_generic_field_two_hops {
        files: {
            "com/example/model/Box.java" => r"
                package com.example.model;
                public class Box<T> {
                    public int count() { return 0; }
                }
            ",
            "com/example/Calls.java" => r"
                package com.example;
                import com.example.model.*;

                public class Calls {
                    static class Node { Box<Node> kids; Node next; }
                    int e(Node n) { return n.next.kids.cou<|>nt(); }
                }
            "
        },
        nav: "com/example/Calls.java", "<|>" => "Box.java"
    }

    test generic_field_method_returns_substituted_type {
        files: {
            "com/example/model/Box.java" => r"
                package com.example.model;
                public class Box<T> {
                    public T first() { return null; }
                }
            ",
            "com/example/Calls.java" => r"
                package com.example;
                import com.example.model.*;

                public class Calls {
                    static class Item { int <def>weight() { return 1; } }
                    static class Holder { Box<Item> items; }
                    int f(Holder h) { return h.items.first().wei<|>ght(); }
                }
            "
        },
        nav: "com/example/Calls.java", "<|>" => "<def>"
    }

    test call_passing_this_as_argument {
        files: {
            "com/example/Calls.java" => r"
                package com.example;

                public class Calls {
                    interface Take { int <def>take(Calls c); }
                    int t2(Take q) { return q.ta<|>ke(this); }
                }
            "
        },
        nav: "com/example/Calls.java", "<|>" => "<def>"
    }

    test overload_picked_by_this_argument {
        files: {
            "com/example/Calls.java" => r"
                package com.example;

                public class Calls {
                    interface Take {
                        int take(String s);
                        int <def>take(Calls c);
                    }
                    int t2(Take q) { return q.ta<|>ke(this); }
                }
            "
        },
        nav: "com/example/Calls.java", "<|>" => "<def>"
    }

    test this_argument_inside_nested_class_has_the_nested_type {
        files: {
            "com/example/Marker.java" => r"
                package com.example;
                public interface Marker {}
            ",
            "com/example/Calls.java" => r"
                package com.example;

                public class Calls {
                    interface Take {
                        int take(String s);
                        int <def>take(Marker m);
                    }
                    class Inner implements Marker {
                        int t(Take q) { return q.ta<|>ke(this); }
                    }
                }
            "
        },
        nav: "com/example/Calls.java", "<|>" => "<def>"
    }
}
