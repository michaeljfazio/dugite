#!/usr/bin/env python3
"""
Patch cardano-ledger ImpSpec modules to dump ALL test cases as CBOR.

cardano-ledger has had two layouts of these modules. capture-ledger-rules.sh
looks which files exist and calls this script accordingly.

A. Up to cardano-node 11.2 (cardano-ledger-conway 1.24). Two files are patched:

1. libs/cardano-ledger-conformance/src/Test/Cardano/Ledger/Conformance/
      ExecSpecRule/Core.hs
   - testConformance: always dump inputs + Haskell output when the env var
     is set (not just on Haskell/Agda divergence).
   - Used by the QuickCheck-based "Constrained Generators" tests:
     ENACT, DELEG, GOVCERT, POOL, CERT, CERTS, GOV.

2. libs/cardano-ledger-conformance/test/Test/Cardano/Ledger/Conformance/
      Imp/Core.hs
   - conformanceHook: always dump inputs + Haskell output when the env var
     is set (not just on divergence).
   - Used by the hook-based ImpSpec tests for every NEWEPOCH (epoch
     boundary) and LEDGER (tx submission) transition.

B. cardano-node 12.0.1 (cardano-ledger 89d02d31, cardano-ledger-conway 1.25).
   One file is patched:

   libs/cardano-ledger-conformance/src/Test/Cardano/Ledger/Conformance/ImpTest.hs
   - withImpInitConformance: the hooks for every LEDGER and NEWEPOCH transition
     dump before they compare. The QuickCheck tests of single rules are not
     dumped; dugite only decodes those vectors, from the corpus of layout A.
   - The LEDGER signal is a StAnnTx and the LEDGER state a LedgerStateWithLimits
     there, neither of which has a CBOR form. Their transaction and their
     LedgerState are dumped, which are what layout A dumps.
   - A Conway transaction is dumped as [body, wits, is_valid, aux] and a Dijkstra
     one as [body, wits, aux, is_valid], each era's own form with the flag.

Output layout:
  $CONFORMANCE_CBOR_DUMP_PATH/<RuleName>/test_<N>/
    conformance_dump_ctx.cbor       (CBOR null in layout B)
    conformance_dump_env.cbor
    conformance_dump_st.cbor
    conformance_dump_sig.cbor
    conformance_dump_st_out.cbor    (absent when the rule fails)
    conformance_dump_failures.cbor  (layout B: the failures when LEDGER fails)
    conformance_dump_era.txt        (not from the QuickCheck tests)

Usage:
  python3 patch-impspec-core.py <ExecSpecRule/Core.hs> <Imp/Core.hs> [<conformance.cabal>]
  python3 patch-impspec-core.py <ImpTest.hs>
"""

import sys
import re


# ──────────────────────────────────────────────────────────────────────────────
# Patch 0: cardano-ledger-conformance.cabal  (add missing build-depends)
# ──────────────────────────────────────────────────────────────────────────────

def patch_cabal_file(path: str) -> None:
    """Add 'filepath' and 'cardano-ledger-api:testlib' to the test-suite tests build-depends.

    The patched Imp/Core.hs imports:
      - System.FilePath  (package: filepath — a GHC boot pkg, but needs explicit listing)
      - Test.Cardano.Ledger.Api.DebugTools  (package: cardano-ledger-api:testlib)
        writeCBOR lives in libs/cardano-ledger-api/testlib/Test/Cardano/Ledger/Api/DebugTools.hs
        under the 'library testlib' (visibility: public) component of cardano-ledger-api.
        Adding only 'cardano-ledger-api' (main lib) does NOT expose Test.* testlib modules.

    These are not in the test-suite's build-depends at the pinned SHA, so we
    patch the cabal file before running 'cabal build'.
    """
    with open(path) as f:
        content = f.read()

    original = content

    # Strategy: find the test-suite section and add missing build-depends.
    # We look for the *first* build-depends entry inside the test-suite block
    # and insert the two missing packages after it.
    #
    # The cabal file uses commas as list separators with each dep on its own line:
    #   build-depends:
    #       base
    #     , other-package
    #
    # We add our two packages after the first dep in the test-suite section.

    # Locate the test-suite block.
    ts_match = re.search(r'^test-suite\s+tests\b', content, re.MULTILINE)
    if not ts_match:
        print(f"[patch-impspec-core] NOTE: no 'test-suite tests' section in {path}; skipping cabal patch")
        return

    ts_start = ts_match.start()

    # Skip past the 'test-suite tests' line itself before searching for the next
    # top-level stanza (library, executable, another test-suite, benchmark, etc.).
    ts_line_end = content.find('\n', ts_start)
    if ts_line_end == -1:
        ts_line_end = len(content)
    else:
        ts_line_end += 1  # include the newline

    next_stanza = re.search(r'^\S', content[ts_line_end:], re.MULTILINE)
    ts_end = (ts_line_end + next_stanza.start()) if next_stanza else len(content)
    ts_block = content[ts_start:ts_end]

    # Idempotency checks.
    if "filepath" in ts_block and "cardano-ledger-api:testlib" in ts_block:
        print(f"[patch-impspec-core] NOTE: cabal deps already present; skipping cabal patch")
        return

    # Find 'build-depends:' inside the block.
    bd_match = re.search(r'\bbuild-depends:', ts_block)
    if not bd_match:
        print(f"[patch-impspec-core] WARNING: no build-depends in test-suite tests; skipping")
        return

    # Find the end of the build-depends list using INDENTATION.
    # The 'build-depends:' header is at some indent level; continuation dep lines
    # are MORE indented.  A new cabal field has the SAME or LESS indent level.
    # A blank line also terminates the block.
    #
    # NOTE: we must NOT use a "contains colon" heuristic here because sub-library
    # deps like "cardano-ledger-conway:{cardano-ledger-conway, testlib}," contain
    # colons and would be misidentified as new fields.
    bd_word_abs = ts_start + bd_match.start()
    # Find the start of the line containing 'build-depends:' so we can measure
    # the true column-0 indentation of the header.
    line_start = content.rfind('\n', 0, bd_word_abs)
    bd_line_abs = (line_start + 1) if line_start >= 0 else 0

    after_bd = content[bd_line_abs:]
    bd_lines = after_bd.split('\n')

    # The header line is "  build-depends:" (indented); measure from column 0.
    bd_header_indent = len(bd_lines[0]) - len(bd_lines[0].lstrip())

    last_bd_line_idx = 0
    for i in range(1, len(bd_lines)):
        line = bd_lines[i]
        if not line.strip():
            # Blank line terminates the block.
            break
        line_indent = len(line) - len(line.lstrip())
        if line_indent <= bd_header_indent:
            # Same or less indent = a new cabal field, not a dep continuation.
            break
        last_bd_line_idx = i

    # Detect whether deps use trailing-comma ("dep,") or leading-comma (", dep") style
    # by examining the first continuation line after the 'build-depends:' header.
    leading_comma_style = (
        len(bd_lines) > 1 and bd_lines[1].lstrip().startswith(',')
    )

    # Compute the insert position: right after the last dep line's newline.
    insert_abs = bd_line_abs
    for i in range(last_bd_line_idx + 1):
        insert_abs += len(bd_lines[i]) + 1  # +1 for '\n'

    # Infer the dep line indent from the first existing dep line.
    dep_indent = " " * (len(bd_lines[1]) - len(bd_lines[1].lstrip())) if len(bd_lines) > 1 else "    "

    # Build the insertion: two packages appended after the last existing dep.
    to_add = ""
    if "filepath" not in ts_block:
        if leading_comma_style:
            to_add += f"{dep_indent}, filepath\n"
        else:
            to_add += f"{dep_indent}filepath,\n"
    if "cardano-ledger-api:testlib" not in ts_block:
        if leading_comma_style:
            to_add += f"{dep_indent}, cardano-ledger-api:testlib\n"
        else:
            to_add += f"{dep_indent}cardano-ledger-api:testlib,\n"

    if to_add:
        content = content[:insert_abs] + to_add + content[insert_abs:]

    _write_if_changed(path, original, content)


# ──────────────────────────────────────────────────────────────────────────────
# Patch 1: ExecSpecRule/Core.hs  (testConformance — QuickCheck path)
# ──────────────────────────────────────────────────────────────────────────────

def patch_exec_spec_rule_core(path: str) -> None:
    with open(path) as f:
        content = f.read()

    original = content

    # 1. Add new imports after UnliftIO.Environment import
    sentinel = "import UnliftIO.Environment (lookupEnv)\n"
    if sentinel not in content:
        _die(path, "Could not find 'import UnliftIO.Environment (lookupEnv)'")
    new_imports = (
        "import Control.Monad.IO.Class (liftIO)\n"
        "import Data.IORef (IORef, atomicModifyIORef', newIORef)\n"
        "import System.IO.Unsafe (unsafePerformIO)\n"
    )
    content = content.replace(sentinel, sentinel + new_imports, 1)

    # 2. Add symbolVal to GHC.TypeLits import
    content = _replace_once(
        content, path,
        "import GHC.TypeLits (KnownSymbol)",
        "import GHC.TypeLits (KnownSymbol, symbolVal)",
    )

    # 3. Add </> to System.FilePath import
    content = _replace_once(
        content, path,
        "import System.FilePath ((<.>))",
        "import System.FilePath ((<.>), (</>))",
    )

    # 4. Add createDirectoryIfMissing to UnliftIO.Directory import
    content = _replace_once(
        content, path,
        "import UnliftIO.Directory (makeAbsolute)",
        "import UnliftIO.Directory (createDirectoryIfMissing, makeAbsolute)",
    )

    # 5. Add global counter before dumpCbor definition
    counter_decl = (
        "{-# NOINLINE conformanceDumpCounter #-}\n"
        "conformanceDumpCounter :: IORef Int\n"
        "conformanceDumpCounter = unsafePerformIO (newIORef 0)\n"
        "\n"
    )
    content = _replace_once(
        content, path,
        "dumpCbor ::\n",
        counter_decl + "dumpCbor ::\n",
    )

    # 6. Patch testConformance to always dump
    old_body = (
        "testConformance ctx trc = property $ do\n"
        "  ConformanceResult implResTest agdaResTest implRes <- runConformance @rule @era ctx trc\n"
        "  globals <- use impGlobalsL\n"
        "  logDoc $ extraInfo @rule @era globals ctx trc (first (T.pack . show) implRes)\n"
        "  checkConformance @rule @_ ctx trc (first (T.pack . show) implResTest) agdaResTest"
    )
    new_body = (
        "testConformance ctx trc@(TRC (env, st, sig)) = property $ do\n"
        "  ConformanceResult implResTest agdaResTest implRes <- runConformance @rule @era ctx trc\n"
        "  globals <- use impGlobalsL\n"
        "  logDoc $ extraInfo @rule @era globals ctx trc (first (T.pack . show) implRes)\n"
        "  -- Always dump when CONFORMANCE_CBOR_DUMP_PATH is set (not divergence-gated).\n"
        "  -- Produces official ImpSpec-generated inputs with authoritative Haskell outputs.\n"
        "  mbyCborDumpPath <- lookupEnv \"CONFORMANCE_CBOR_DUMP_PATH\"\n"
        "  case mbyCborDumpPath of\n"
        "    Just basePath -> do\n"
        "      n <- liftIO $ atomicModifyIORef' conformanceDumpCounter (\\i -> (i + 1, i + 1))\n"
        "      let ruleName = symbolVal (Proxy @rule)\n"
        "          testDir = basePath </> ruleName </> (\"test_\" ++ show n)\n"
        "      createDirectoryIfMissing True testDir\n"
        "      dumpCbor testDir ctx \"conformance_dump_ctx\"\n"
        "      dumpCbor testDir env \"conformance_dump_env\"\n"
        "      dumpCbor testDir st \"conformance_dump_st\"\n"
        "      dumpCbor testDir sig \"conformance_dump_sig\"\n"
        "      case implRes of\n"
        "        Right (st', _) -> dumpCbor testDir st' \"conformance_dump_st_out\"\n"
        "        Left _ -> pure ()\n"
        "    Nothing -> pure ()\n"
        "  checkConformance @rule @_ ctx trc (first (T.pack . show) implResTest) agdaResTest"
    )
    content = _replace_once(content, path, old_body, new_body)

    _write_if_changed(path, original, content)


# ──────────────────────────────────────────────────────────────────────────────
# Patch 2: Imp/Core.hs  (conformanceHook — ImpSpec hook path)
# ──────────────────────────────────────────────────────────────────────────────

def patch_imp_core(path: str) -> None:
    with open(path) as f:
        content = f.read()

    original = content

    # 1. Add new imports after 'import UnliftIO (evaluateDeep)'
    sentinel = "import UnliftIO (evaluateDeep)\n"
    if sentinel not in content:
        _die(path, "Could not find 'import UnliftIO (evaluateDeep)'")
    new_imports = (
        # `Imp/Core.hs` imports Cardano.Ledger.Core with an explicit list that
        # does NOT include `eraProtVerLow` (cardano-ledger a88b60bd narrowed it
        # to `(EraRule)`), but the dump block below needs it for `writeCBOR`.
        #
        # This is deliberately asymmetric with `patch_exec_spec_rule_core`:
        # `ExecSpecRule/Core.hs` already has `import Cardano.Ledger.Core
        # (Era, EraRule, eraProtVerLow)`, and cardano-ledger builds with
        # `-Werror=unused-imports`, so adding it there too fails the build with
        # "The import of 'Cardano.Ledger.Core' is redundant". Add it here only.
        "import Cardano.Ledger.Core (eraName, eraProtVerLow)\n"
        "import Control.Monad.IO.Class (liftIO)\n"
        "import Data.IORef (IORef, atomicModifyIORef', newIORef)\n"
        "import System.FilePath ((<.>), (</>))\n"
        "import System.IO.Unsafe (unsafePerformIO)\n"
        "import Test.Cardano.Ledger.Api.DebugTools (writeCBOR)\n"
        "import UnliftIO.Directory (createDirectoryIfMissing)\n"
        "import UnliftIO.Environment (lookupEnv)\n"
    )
    content = content.replace(sentinel, sentinel + new_imports, 1)

    # 2. Add global counter before conformanceHook definition
    counter_decl = (
        "{-# NOINLINE hookDumpCounter #-}\n"
        "hookDumpCounter :: IORef Int\n"
        "hookDumpCounter = unsafePerformIO (newIORef 0)\n"
        "\n"
    )
    sentinel2 = "conformanceHook ::\n"
    if sentinel2 not in content:
        _die(path, "Could not find 'conformanceHook ::' definition")
    content = content.replace(sentinel2, counter_decl + sentinel2, 1)

    # 3. Patch conformanceHook to always dump when env var is set.
    #    The original function opens with a single `impAnn` call; we prepend
    #    the dump block in a do-expression before it.
    # Upstream has swapped the `ctx` / `trc` parameter order at least once
    # (cardano-ledger a88b60bd moved `trc` ahead of `ctx`), so accept either
    # spelling. The injected body below binds only names that exist in both
    # (`ctx`, `env`, `state`, `signal`), so the order itself does not matter.
    hook_param_orders = (
        "globals ctx trc@(TRC (env, state, signal))",
        "globals trc@(TRC (env, state, signal)) ctx",
    )
    matched_params = next(
        (params for params in hook_param_orders
         if f"conformanceHook {params} impRuleResult =\n" in content),
        None,
    )
    if matched_params is None:
        _die(
            path,
            "Could not find the `conformanceHook` equation in any known parameter "
            "order. Upstream changed its signature again; update "
            "`hook_param_orders`. Tried:\n  "
            + "\n  ".join(hook_param_orders),
        )
    old_hook_start = (
        f"conformanceHook {matched_params} impRuleResult =\n"
        "  impAnn (\"Conformance hook (\" <> symbolVal (Proxy @rule) <> \")\") $ do\n"
    )
    new_hook_start = (
        f"conformanceHook {matched_params} impRuleResult = do\n"
        "  -- Always dump when CONFORMANCE_CBOR_DUMP_PATH is set (not divergence-gated).\n"
        "  -- Captures NEWEPOCH (epoch boundaries) and LEDGER (tx submissions) vectors.\n"
        "  mbyCborDumpPath <- lookupEnv \"CONFORMANCE_CBOR_DUMP_PATH\"\n"
        "  case mbyCborDumpPath of\n"
        "    Just basePath -> do\n"
        "      let ruleName = symbolVal (Proxy @rule)\n"
        "      n <- liftIO $ atomicModifyIORef' hookDumpCounter (\\i -> (i + 1, i + 1))\n"
        "      let testDir = basePath </> ruleName </> (\"test_\" ++ show n)\n"
        "      createDirectoryIfMissing True testDir\n"
        "      -- The era the vector was produced in: the ImpSpec runs every era's\n"
        "      -- specs (Conway and Dijkstra at cardano-ledger-conway 1.24), and\n"
        "      -- capture-ledger-rules.sh keeps only the eras it is told to.\n"
        "      liftIO $ writeFile (testDir </> \"conformance_dump_era\" <.> \"txt\") (eraName @era)\n"
        "      writeCBOR (eraProtVerLow @era) (testDir </> \"conformance_dump_ctx\" <.> \"cbor\") ctx\n"
        "      writeCBOR (eraProtVerLow @era) (testDir </> \"conformance_dump_env\" <.> \"cbor\") env\n"
        "      writeCBOR (eraProtVerLow @era) (testDir </> \"conformance_dump_st\" <.> \"cbor\") state\n"
        "      writeCBOR (eraProtVerLow @era) (testDir </> \"conformance_dump_sig\" <.> \"cbor\") signal\n"
        "      case impRuleResult of\n"
        "        Right (state', _) ->\n"
        "          writeCBOR (eraProtVerLow @era) (testDir </> \"conformance_dump_st_out\" <.> \"cbor\") state'\n"
        "        Left _ -> pure ()\n"
        "    Nothing -> pure ()\n"
        "  impAnn (\"Conformance hook (\" <> symbolVal (Proxy @rule) <> \")\") $ do\n"
    )
    content = _replace_once(content, path, old_hook_start, new_hook_start)

    _write_if_changed(path, original, content)


# ──────────────────────────────────────────────────────────────────────────────
# Layout B: ImpTest.hs  (withImpInitConformance)
# ──────────────────────────────────────────────────────────────────────────────

# The packages of all these imports are dependencies of the library already.
IMP_TEST_IMPORTS = """\
import Cardano.Ledger.Binary (EncCBOR, serialize')
import Cardano.Ledger.Conway (ConwayEra, Tx (..))
import Cardano.Ledger.Core (TopTx, eraName, eraProtVerLow, txStAnnTxG)
import Cardano.Ledger.Dijkstra (DijkstraEra)
import Cardano.Ledger.Shelley.LedgerState (LedgerStateWithLimits (..))
import Control.Monad.IO.Class (liftIO)
import qualified Data.ByteString as BS
import Data.IORef (IORef, atomicModifyIORef', newIORef)
import Lens.Micro ((^.))
import System.IO.Unsafe (unsafePerformIO)
import Test.Cardano.Ledger.Shelley.ImpTest (ShelleyEraImp)
import UnliftIO.Directory (createDirectoryIfMissing)
import UnliftIO.Environment (lookupEnv)
"""

IMP_TEST_DUMP = """\
{-# NOINLINE dumpCounter #-}
dumpCounter :: IORef Int
dumpCounter = unsafePerformIO (newIORef 0)

-- | A transaction with its phase-2 flag. `Tx l ConwayEra` itself has no `EncCBOR`.
class DumpTx era where
  dumpTx :: Tx TopTx era -> BS.ByteString

instance DumpTx ConwayEra where
  dumpTx = serialize' (eraProtVerLow @ConwayEra) . unConwayTx

instance DumpTx DijkstraEra where
  dumpTx = serialize' (eraProtVerLow @DijkstraEra)

-- | Write the files of one vector when CONFORMANCE_CBOR_DUMP_PATH is set.
dumpVector ::
  forall era.
  ShelleyEraImp era =>
  String ->
  [(String, BS.ByteString)] ->
  ImpTestM era ()
dumpVector ruleName files = do
  mbyPath <- lookupEnv "CONFORMANCE_CBOR_DUMP_PATH"
  case mbyPath of
    Nothing -> pure ()
    Just basePath -> do
      n <- liftIO $ atomicModifyIORef' dumpCounter (\\i -> (i + 1, i + 1))
      let testDir = basePath <> "/" <> ruleName <> "/test_" <> show n
      createDirectoryIfMissing True testDir
      liftIO $ do
        writeFile (testDir <> "/conformance_dump_era.txt") (eraName @era)
        mapM_
          (\\(name, bytes) -> BS.writeFile (testDir <> "/conformance_dump_" <> name <> ".cbor") bytes)
          (("ctx", BS.singleton 0xf6) : files)

dumpLedger ::
  forall era.
  (ShelleyEraImp era, DumpTx era) =>
  TRC (EraRule "LEDGER" era) ->
  Either
    (NonEmpty (PredicateFailure (EraRule "LEDGER" era)))
    (State (EraRule "LEDGER" era), [Event (EraRule "LEDGER" era)]) ->
  ImpTestM era ()
dumpLedger (TRC (env, st, sig)) res =
  dumpVector @era "LEDGER" $
    [ ("env", enc env)
    , ("st", enc (lswlLedgerState st))
    , ("sig", dumpTx @era (sig ^. txStAnnTxG))
    , case res of
        Right (st', _) -> ("st_out", enc (lswlLedgerState st'))
        Left failures -> ("failures", enc failures)
    ]
  where
    enc :: EncCBOR a => a -> BS.ByteString
    enc = serialize' (eraProtVerLow @era)

dumpNewEpoch ::
  forall era.
  ShelleyEraImp era =>
  TRC (EraRule "NEWEPOCH" era) ->
  State (EraRule "NEWEPOCH" era) ->
  ImpTestM era ()
dumpNewEpoch (TRC (env, st, sig)) st' =
  dumpVector @era "NEWEPOCH" $
    [("env", enc env), ("st", enc st), ("sig", enc sig), ("st_out", enc st')]
  where
    enc :: EncCBOR a => a -> BS.ByteString
    enc = serialize' (eraProtVerLow @era)

"""


def patch_imp_test(path: str) -> None:
    with open(path) as f:
        content = f.read()

    original = content

    # cabal.project builds the package with -Werror.
    head = "{-# LANGUAGE AllowAmbiguousTypes #-}\n"
    content = _replace_once(content, path, head, "{-# OPTIONS_GHC -Wwarn #-}\n" + head)

    sentinel = "import UnliftIO (evaluateDeep)\n"
    content = _replace_once(content, path, sentinel, sentinel + IMP_TEST_IMPORTS)

    sentinel = "withImpInitConformance ::\n  forall era.\n  ( "
    content = _replace_once(
        content, path, sentinel,
        IMP_TEST_DUMP + sentinel + "ShelleyEraImp era\n  , DumpTx era\n  , ",
    )

    for hook, old, dump in (
        ("modifyImpInitPostSubmitTxHook", "submitTxConformanceHook", "dumpLedger"),
        ("modifyImpInitPostEpochBoundaryHook", "epochBoundaryConformanceHook", "dumpNewEpoch"),
    ):
        content = _replace_once(
            content, path,
            f"    . {hook} {old}\n",
            f"    . {hook} @era (\\trc res -> {dump} @era trc res >> {old} trc res)\n",
        )

    _write_if_changed(path, original, content)


# ──────────────────────────────────────────────────────────────────────────────
# Helpers
# ──────────────────────────────────────────────────────────────────────────────

def _replace_once(content: str, path: str, old: str, new: str) -> str:
    if old not in content:
        _die(path, f"Could not find:\n{old!r}")
    return content.replace(old, new, 1)


def _write_if_changed(path: str, original: str, content: str) -> None:
    if content == original:
        print(f"ERROR: No changes made to {path}", file=sys.stderr)
        sys.exit(1)
    with open(path, "w") as f:
        f.write(content)
    print(f"[patch-impspec-core] Patched: {path}")


def _die(path: str, msg: str) -> None:
    print(f"ERROR in {path}: {msg}", file=sys.stderr)
    sys.exit(1)


# ──────────────────────────────────────────────────────────────────────────────
# Entry point
# ──────────────────────────────────────────────────────────────────────────────

if __name__ == "__main__":
    if len(sys.argv) == 2:
        patch_imp_test(sys.argv[1])
        sys.exit(0)
    if len(sys.argv) not in (3, 4):
        print(
            f"Usage: {sys.argv[0]} <ExecSpecRule/Core.hs> <Imp/Core.hs> [<conformance.cabal>]\n"
            f"       {sys.argv[0]} <ImpTest.hs>",
            file=sys.stderr,
        )
        sys.exit(1)
    patch_exec_spec_rule_core(sys.argv[1])
    patch_imp_core(sys.argv[2])
    if len(sys.argv) == 4:
        patch_cabal_file(sys.argv[3])
