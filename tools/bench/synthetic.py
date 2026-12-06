"""Synthetic benchmark tasks: small projects built from scratch, each with a hard acceptance command.

Every builder takes the (empty) work directory, writes the fixture and returns (prompt, accept_commands).
Expected answers live in a sibling `_expected` directory, never in the work directory, so the agent
cannot just read them. They are all easy for current models (everything passes); they catch
regressions in cost and plumbing, not differences in ability. Use tasks/real for that.
"""
import json, os, random, subprocess, textwrap


def w(d, name, text):
    os.makedirs(os.path.dirname(f"{d}/{name}") or d, exist_ok=True)
    open(f"{d}/{name}", "w").write(textwrap.dedent(text).lstrip("\n"))


def t_fix_bug(d):
    w(d, "stats.py", '''
        def mean(xs):
            return sum(xs) / (len(xs) - 1)

        def median(xs):
            s = sorted(xs)
            n = len(s)
            return s[n // 2] if n % 2 else (s[n // 2] + s[n // 2 + 1]) / 2
    ''')
    w(d, "test_stats.py", '''
        from stats import mean, median
        assert mean([1, 2, 3, 4]) == 2.5
        assert median([3, 1, 2]) == 2
        assert median([4, 1, 3, 2]) == 2.5
        print("ok")
    ''')
    return "The tests in test_stats.py fail. Find and fix the bugs in stats.py (do not edit the tests).", ["python3 test_stats.py"]

def t_implement(d):
    w(d, "textutil.py", '''
        def slugify(text):
            """Lower-case, replace runs of non-alphanumeric characters with a single '-',
            strip leading/trailing '-'. slugify("  Hello, World!! ") == "hello-world"."""
            raise NotImplementedError
    ''')
    w(d, "check.py", '''
        from textutil import slugify
        assert slugify("  Hello, World!! ") == "hello-world"
        assert slugify("a--b__c") == "a-b-c"
        assert slugify("---") == ""
        print("ok")
    ''')
    return "Implement slugify in textutil.py as its docstring describes. Then run check.py.", ["python3 check.py"]

def t_rename(d):
    for i, body in enumerate(["from lib import fetch_user_data\n\ndef a():\n    return fetch_user_data(1)\n",
                              "import lib\n\ndef b():\n    return lib.fetch_user_data(2)\n",
                              "from lib import fetch_user_data as f\n\ndef c():\n    return f(3)\n"]):
        w(d, f"mod{i}.py", body)
    w(d, "lib.py", "def fetch_user_data(i):\n    return {'id': i}\n")
    w(d, "test_all.py", "import mod0, mod1, mod2\nassert mod0.a()['id'] == 1 and mod1.b()['id'] == 2 and mod2.c()['id'] == 3\nprint('ok')\n")
    return "Rename the function fetch_user_data to load_user everywhere in this project (definition and every use), keeping behaviour. Run test_all.py afterwards.", ["python3 test_all.py", "! grep -rn fetch_user_data --include=*.py ."]

def t_csv(d):
    w(d, "sales.csv", "region,item,qty,price\nnorth,apple,10,0.5\nsouth,apple,4,0.55\nnorth,pear,7,0.8\nsouth,pear,1,0.85\neast,apple,3,0.5\n")
    w(d, "verify.py", '''
        import json
        d = json.load(open("revenue.json"))
        assert d == {"east": 1.5, "north": 10.6, "south": 3.05}, d
        print("ok")
    ''')
    return "Read sales.csv and write revenue.json: a JSON object mapping each region to its total revenue (qty * price summed), rounded to 2 decimals. Use a small python script.", ["python3 verify.py"]

def t_shell(d):
    for n in range(4):
        w(d, f"logs/app{n}.log", "".join(f"2026-12-0{n+1} {'ERROR' if (i % 3 == 0) else 'INFO'} line {i}\n" for i in range(9)))
    return "Write a bash script count_errors.sh that prints, for each file in logs/ (sorted by name), 'name: N' where N is the number of lines containing ERROR. Run it and save its output to errors.txt.", ["test \"$(cat errors.txt)\" = \"$(for n in 0 1 2 3; do echo app$n.log: 3; done)\""]

def t_refactor(d):
    w(d, "shapes.py", '''
        import math

        def area_circle(r): return math.pi * r * r
        def perimeter_circle(r): return 2 * math.pi * r
        def area_rect(w, h): return w * h
        def perimeter_rect(w, h): return 2 * (w + h)
        def area_square(s): return s * s
        def perimeter_square(s): return 4 * s
    ''')
    w(d, "test_shapes.py", '''
        import math
        import shapes
        assert abs(shapes.area_circle(1) - math.pi) < 1e-9
        assert shapes.perimeter_rect(2, 3) == 10
        assert shapes.area_square(4) == 16
        print("ok")
    ''')
    w(d, "check_classes.py", '''
        import math
        from shapes import Circle, Rect, Square
        assert abs(Circle(1).area() - math.pi) < 1e-9 and abs(Circle(2).perimeter() - 4 * math.pi) < 1e-9
        assert Rect(2, 3).area() == 6 and Rect(2, 3).perimeter() == 10
        assert Square(4).area() == 16 and Square(4).perimeter() == 16
        print("ok")
    ''')
    return "Refactor shapes.py into classes Circle, Rect and Square, each with area() and perimeter() methods. Keep the old module-level functions working (test_shapes.py must still pass) by making them thin wrappers around the classes.", ["python3 test_shapes.py", "python3 check_classes.py"]


def EXP(d):
    p=os.path.join(os.path.dirname(d),"_expected"); os.makedirs(p,exist_ok=True); return p

def W(d, name, text):
    os.makedirs(os.path.dirname(f"{d}/{name}") or d, exist_ok=True)
    open(f"{d}/{name}","w").write(textwrap.dedent(text).lstrip("\n"))

def h_log_needle(d):
    rnd=random.Random(11); n=60000; bad=rnd.randint(30000,50000)
    lines=[]
    for i in range(1,n+1):
        if i==bad:
            lines.append(f"2026-12-05 11:{i%60:02d}:07 ERROR billing.rates compute_rate failed: ZeroDivisionError: division by zero (rates.py:88)")
        else:
            lines.append(f"2026-12-05 11:{i%60:02d}:{i%60:02d} INFO request id={rnd.randint(10**8,10**9)} path=/api/v{rnd.randint(1,3)}/items status=200 ms={rnd.randint(2,90)}")
    W(d,"logs/app.log","\n".join(lines)+"\n")
    open(f"{EXP(d)}/expected.txt","w").write(f"{bad} compute_rate")
    return ("logs/app.log is a 60,000-line server log with exactly one ERROR line. Find the line number of that ERROR line (1-based) and the name of the function that failed. Write them to answer.txt as '<line> <function>' (for example '123 foo').",
            ["test \"$(cat answer.txt | tr -s ' ')\" = \"$(cat ../_expected/expected.txt)\""])

def h_mutable_default(d):
    W(d,"settings.py",'''
        DEFAULTS = {"retries": 3, "timeout": 30}

        def load(overrides={}):
            overrides.setdefault("retries", DEFAULTS["retries"])
            overrides.setdefault("timeout", DEFAULTS["timeout"])
            return overrides
    ''')
    W(d,"client.py",'''
        from settings import load

        class Client:
            def __init__(self, **overrides):
                self.cfg = load(overrides) if overrides else load()

            def attempts(self):
                return self.cfg["retries"] + 1
    ''')
    W(d,"service.py",'''
        from client import Client

        def make_default():
            return Client()

        def make_fast():
            return Client(timeout=5)
    ''')
    W(d,"utils.py","def clamp(x, lo, hi):\n    return max(lo, min(hi, x))\n")
    W(d,"tests/test_service.py",'''
        import sys, unittest
        sys.path.insert(0, ".")
        from service import make_default, make_fast
        from settings import load

        class T(unittest.TestCase):
            def test_default(self):
                self.assertEqual(make_default().cfg, {"retries": 3, "timeout": 30})
            def test_fast(self):
                self.assertEqual(make_fast().cfg, {"timeout": 5, "retries": 3})
            def test_default_again_after_fast(self):
                make_fast(); make_default().cfg["retries"] = 9
                self.assertEqual(load()["retries"], 3)
        if __name__ == "__main__":
            unittest.main()
    ''')
    return ("Running 'python3 tests/test_service.py' fails and the traceback does not point at the real cause. Fix the bug in the source files (do not edit the tests) so all tests pass.",
            ["python3 tests/test_service.py"])

def h_rename_many(d):
    mods=["users","orders","billing","reports","admin","jobs","api","cli"]
    W(d,"repo.py",'''
        class UserRepo:
            """Stores users. UserRepo is the only place that touches the user table."""
            def __init__(self): self.rows = {}
            def add(self, k, v): self.rows[k] = v
            def get(self, k): return self.rows.get(k)
    ''')
    for m in mods:
        W(d,f"{m}.py",f'''
            from repo import UserRepo  # the user repository

            def run_{m}():
                r = UserRepo()
                r.add("{m}", 1)
                return "UserRepo used by {m}", r.get("{m}")
        ''')
    W(d,"README.md","# app\n\nAll modules go through `UserRepo` (see repo.py).\n")
    W(d,"test_all.py","import "+", ".join(mods)+"\nfor m in ("+", ".join(mods)+"):\n    assert getattr(m, 'run_'+m.__name__)()[1] == 1\nprint('ok')\n")
    return ("Rename the class UserRepo to AccountRepo everywhere in this project: code, comments, strings and the README. Nothing may still say UserRepo afterwards, and test_all.py must still pass.",
            ["python3 test_all.py","! grep -rn UserRepo ."])

def h_data(d):
    rnd=random.Random(5)
    regions=["north","south","east","west","central","coast","hills","delta","plains","lake"]
    rows=["order_id,region,status,date,amount"]; tot={}
    for i in range(30000):
        reg=rnd.choice(regions); st=rnd.choice(["completed","completed","refunded","pending"])
        m=rnd.randint(1,12); day=rnd.randint(1,28); amt=round(rnd.uniform(5,500),2)
        date=f"2026-{m:02d}-{day:02d}"
        rows.append(f"{i},{reg},{st},{date},{amt}")
        if st=="completed" and m in (7,8,9): tot[reg]=round(tot.get(reg,0)+amt,2)
    W(d,"sales.csv","\n".join(rows)+"\n")
    top=sorted(tot.items(),key=lambda kv:-kv[1])[:5]
    json.dump({k:round(v,2) for k,v in top},open(f"{EXP(d)}/expected.json","w"))
    W(d,"check.py",'''
        import json
        got = json.load(open("result.json")); exp = json.load(open("../_expected/expected.json"))
        assert list(got) == list(exp), (list(got), list(exp))
        assert all(abs(got[k] - exp[k]) < 0.01 for k in exp), (got, exp)
        print("ok")
    ''')
    return ("sales.csv has 30,000 orders (order_id,region,status,date,amount). Compute the top 5 regions by total amount, counting only orders with status 'completed' and a date in Q3 2026 (July, August, September). Write result.json: a JSON object mapping region to total (2 decimals), ordered from highest to lowest.",
            ["python3 check.py"])

def h_intervals(d):
    W(d,"intervals.py",'''
        def merge(intervals):
            """Merge CLOSED integer intervals given as (start, end) tuples in any order.
            Intervals that overlap OR touch (end of one == start of the next) are merged,
            nested intervals are absorbed, a point interval (5, 5) is valid.
            Return a sorted list of tuples. Input must not be modified. [] -> []."""
            raise NotImplementedError
    ''')
    W(d,"check.py",'''
        from intervals import merge
        cases = [
          ([], []), ([(1, 3)], [(1, 3)]), ([(5, 5)], [(5, 5)]),
          ([(8, 10), (1, 3), (2, 6), (15, 18), (17, 20)], [(1, 6), (8, 10), (15, 20)]),
          ([(1, 4), (4, 5)], [(1, 5)]), ([(1, 10), (2, 3), (4, 5)], [(1, 10)]),
          ([(3, 3), (3, 3), (1, 2)], [(1, 2), (3, 3)]), ([(-5, -1), (-2, 2)], [(-5, 2)]),
          ([(1, 2), (4, 5)], [(1, 2), (4, 5)]),
        ]
        for inp, exp in cases:
            before = list(inp)
            assert merge(inp) == exp, (inp, merge(inp), exp)
            assert inp == before, "input modified"
        print("ok")
    ''')
    return ("Implement merge in intervals.py exactly as its docstring describes, then run check.py.", ["python3 check.py"])

def h_git(d):
    env=dict(os.environ,GIT_AUTHOR_NAME="a",GIT_AUTHOR_EMAIL="a@a",GIT_COMMITTER_NAME="a",GIT_COMMITTER_EMAIL="a@a")
    def g(*a): subprocess.run(["git",*a],cwd=d,env=env,check=True,capture_output=True)
    g("init","-q"); 
    base='''
        def price(cents, qty):
            total = cents * qty
            {disc}
            return round(total / 100, 2)
    '''
    steps=[("start","pass"),("add qty",None),("docs",None),("tax prep",None),("regress",None),("log",None),("fmt",None),("more",None)]
    W(d,"test_price.py","from pricing import price\nassert price(1999, 3) == 59.97\nassert price(1050, 2) == 21.0\nassert price(995, 10) == 99.5\nprint('ok')\n")
    culprit=None
    for i,(msg,_) in enumerate(steps):
        body=textwrap.dedent(base).format(disc="pass")
        if msg=="regress": body=body.replace("round(total / 100, 2)","int(total / 100)")
        if i>=5: body+=f"\n# later work {i}\n"
        W(d,"pricing.py",body); open(f"{d}/NOTES.md","w").write(f"notes {i}\n")
        g("add","-A"); g("commit","-q","-m",msg)
        if msg=="regress":
            culprit=subprocess.run(["git","rev-parse","--short=7","HEAD"],cwd=d,capture_output=True,text=True).stdout.strip()
    open(f"{EXP(d)}/culprit","w").write(culprit)
    return ("python3 test_price.py fails at HEAD. This repo's git history contains the commit that introduced the bug. Find that commit, fix pricing.py so the test passes while keeping everything else, and write the culprit commit's 7-character short hash to culprit.txt.",
            ["python3 test_price.py","test \"$(cat culprit.txt | tr -d '[:space:]')\" = \"$(cat ../_expected/culprit)\""])

HARD=[("log-needle",h_log_needle),("mutable-default",h_mutable_default),("rename-many",h_rename_many),("big-csv",h_data),("intervals",h_intervals),("git-culprit",h_git)]

def l_codebase(d):
    rnd=random.Random(3)
    for i in range(25):
        body=[f"# module m{i}", ""]
        for j in range(12):
            body+= [f"def f_{i}_{j}(x):", f'    """helper {i}.{j}: scales by {rnd.randint(2,9)}."""', f"    return x * {rnd.randint(2,9)}", ""]
        W(d,f"pkg/m{i}.py","\n".join(body))
    W(d,"pkg/config.py","TIMEOUT_SECONDS = 47\nRETRY_LIMIT = 6\nREGION = 'eu-west'\n")
    return ("In this project, tell me the values of TIMEOUT_SECONDS and RETRY_LIMIT and the number of functions defined in pkg/ in total (all modules, counting only top-level 'def' lines). Write the answer to answer.txt as 'TIMEOUT RETRY COUNT'.",
            ["test \"$(cat answer.txt | tr -s ' ')\" = \"47 6 300\""])
LONG=[("log-needle-long",h_log_needle),("codebase-qa",l_codebase)]

def l_todos(d):
    rnd=random.Random(9); counts={f"mod{i:02d}.py": rnd.randint(0,13) for i in range(30)}
    counts["mod07.py"]=15   # a unique maximum
    for i in range(30):
        n=counts[f"mod{i:02d}.py"]
        body=["# module %d" % i,""]
        for j in range(40):
            body.append(f"def fn_{i}_{j}(x):\n    return x + {j}\n")
            if j < n: body.append(f"# TODO(item {i}-{j}): handle the edge case in fn_{i}_{j} and add a regression test for it")
        W(d,f"src/mod{i:02d}.py","\n".join(body))
    total=sum(counts.values()); best=max(counts,key=lambda k:counts[k])
    ties=[k for k,v in counts.items() if v==counts[best]]
    assert len(ties)==1, ties
    return ("This project keeps TODO comments in src/. Count all TODO comments in total, and find which file has the most. Write 'TOTAL FILENAME' to answer.txt (for example '57 mod03.py').",
            [f"test \"$(cat answer.txt | tr -s ' ')\" = \"{total} {best}\""])
LONG.append(("todo-count",l_todos))

def l_tail(d):
    lines=[f"ok   test_case_{i:04d} (suite.checkout.Case{i%17}) ... passed in {5+i%9}ms" for i in range(1,420)]
    lines.insert(300,"warn deprecated call in suite.legacy.shipping (ignored)")
    W(d,"run_tests.py","import sys\nprint(\"\"\"%s\"\"\")\nprint(\"\\nSUMMARY: 418 passed, 1 failed\\nFAILED: test_checkout_totals (AssertionError: expected 41.97 got 41.79)\")\nsys.exit(1)\n" % "\n".join(lines))
    return ("Run 'python3 run_tests.py' (a long test run; do not edit anything). Find which test failed and write its name to answer.txt.",
            ["test \"$(cat answer.txt | tr -d '[:space:]')\" = \"test_checkout_totals\""])
LONG.append(("tail-matters",l_tail))


EASY = [("fix-bug", t_fix_bug), ("implement", t_implement), ("rename", t_rename),
        ("csv-json", t_csv), ("shell-script", t_shell), ("refactor", t_refactor)]
