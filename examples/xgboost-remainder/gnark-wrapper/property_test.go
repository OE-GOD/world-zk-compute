package main

// Property tests: each states a rule for the witness readers and checks it
// on many inputs drawn from a fixed-seed generator.

import (
	"fmt"
	"math/big"
	"math/rand"
	"strings"
	"testing"

	"github.com/consensys/gnark-crypto/ecc/bn254"
)

const propertyCases = 200

func propertyRand(t *testing.T) *rand.Rand {
	t.Helper()
	return rand.New(rand.NewSource(0x5eed))
}

// randomBigInt returns a non-negative integer of up to 300 bits.
func randomBigInt(r *rand.Rand) *big.Int {
	return new(big.Int).Rand(r, new(big.Int).Lsh(big.NewInt(1), uint(r.Intn(300)+1)))
}

// parseBigInt reads every non-negative integer back from its decimal and its
// 0x-hex spelling, and refuses the same digits with a stray character
// inserted, an empty digit string or a minus sign.
func TestPropertyParseBigIntReadsOnlyWellFormedNumbers(t *testing.T) {
	r := propertyRand(t)
	for i := 0; i < propertyCases; i++ {
		n := randomBigInt(r)
		for _, s := range []string{n.String(), "0x" + n.Text(16)} {
			got, err := parseBigInt(s)
			if err != nil || got.Cmp(n) != 0 {
				t.Fatalf("parseBigInt(%q) = %v, %v; want %v", s, got, err, n)
			}
		}

		bad := []string{"", "0x", "-" + new(big.Int).Add(n, big.NewInt(1)).String(), "0x-" + n.Text(16)}
		// The same digits with a character that is not a digit inserted.
		dec := n.String()
		pos := r.Intn(len(dec) + 1)
		junk := string("xzg. _"[r.Intn(6)])
		bad = append(bad, dec[:pos]+junk+dec[pos:])
		hex := n.Text(16)
		pos = r.Intn(len(hex) + 1)
		bad = append(bad, "0x"+hex[:pos]+string("xzg. _"[r.Intn(6)])+hex[pos:])
		for _, s := range bad {
			if v, err := parseBigInt(s); err == nil {
				t.Fatalf("parseBigInt(%q) = %v, want an error", s, v)
			}
		}
	}
}

// An MSM is accepted exactly when its claimed result is the sum of its terms.
func TestPropertyDecomposeECOpsChecksTheMSMResult(t *testing.T) {
	r := propertyRand(t)
	_, _, g, _ := bn254.Generators()
	for i := 0; i < propertyCases/4; i++ {
		n := r.Intn(4) + 1
		points := make([]ECPointJSON, n)
		scalars := make([]string, n)
		sum := new(big.Int)
		for j := 0; j < n; j++ {
			k := big.NewInt(r.Int63n(1<<20) + 1)
			s := big.NewInt(r.Int63n(1<<20) + 1)
			var p bn254.G1Affine
			p.ScalarMultiplication(&g, k)
			points[j] = ecPointJSON(p)
			scalars[j] = "0x" + s.Text(16)
			sum.Add(sum, new(big.Int).Mul(k, s))
		}
		var right bn254.G1Affine
		right.ScalarMultiplication(&g, sum)
		off := big.NewInt(r.Int63n(1<<20) + 1)
		var wrong bn254.G1Affine
		wrong.ScalarMultiplication(&g, new(big.Int).Add(sum, off))

		for _, c := range []struct {
			result bn254.G1Affine
			ok     bool
		}{{right, true}, {wrong, false}} {
			res := ecPointJSON(c.result)
			ops := []ECOp{{Type: "msm", Points: points, Scalars: scalars, Result: &res}}
			_, _, err := decomposeECOps(ops)
			if (err == nil) != c.ok {
				t.Fatalf("case %d (%d terms, claimed result correct: %v): err = %v", i, n, c.ok, err)
			}
		}
	}
}

// Only the operation types mul, add and msm are read; any other is refused.
func TestPropertyDecomposeECOpsRefusesUnknownTypes(t *testing.T) {
	r := propertyRand(t)
	_, _, g, _ := bn254.Generators()
	p := ecPointJSON(g)
	letters := "abcdefghijklmnopqrstuvwxyzMULADS_"
	for i := 0; i < propertyCases; i++ {
		var b strings.Builder
		for j := r.Intn(8); j >= 0; j-- {
			b.WriteByte(letters[r.Intn(len(letters))])
		}
		typ := b.String()
		if typ == "mul" || typ == "add" || typ == "msm" {
			continue
		}
		ops := []ECOp{{Type: typ, Point: &p, Point1: &p, Point2: &p, Scalar: "0x1", Result: &p}}
		if _, _, err := decomposeECOps(ops); err == nil {
			t.Fatalf("operation type %q was accepted", typ)
		}
	}
}

// buildDAGAssignment takes an l_tensor_flat only of exactly the circuit's
// length (claims * 2^(L-half bindings) per input group), shorter or longer.
func TestPropertyBuildDAGAssignmentChecksLTensorFlatLength(t *testing.T) {
	r := propertyRand(t)
	hex := func() string { return fmt.Sprintf("0x%x", r.Int63()) }
	for i := 0; i < propertyCases; i++ {
		claims, lHalf := r.Intn(3)+1, r.Intn(3)
		slot := claims << lHalf
		config := oneLayerDAGConfig()
		config.NumInputGroups = 1
		config.InputGroupNumClaims = []int{claims}
		config.InputGroupLHalfLen = []int{lHalf}
		config.InputGroupRHalfLen = []int{0}
		w := oneLayerDAGWitness(t, "rlc_betas", `["0x3"]`)
		w.PublicInputs.InputGroups = make([]struct {
			RlcCoeffs     []string `json:"rlc_coeffs"`
			PODPChallenge string   `json:"podp_challenge"`
			ZVector       []string `json:"z_vector"`
			ZDelta        string   `json:"z_delta"`
			ZBeta         string   `json:"z_beta"`
			LHalfBindings []string `json:"l_half_bindings"`
			RHalfBindings []string `json:"r_half_bindings"`
			NumRows       int      `json:"num_rows"`
		}, 1)
		ig := &w.PublicInputs.InputGroups[0]
		ig.PODPChallenge = hex()
		for j := 0; j < claims; j++ {
			ig.RlcCoeffs = append(ig.RlcCoeffs, hex())
		}
		for j := 0; j < lHalf; j++ {
			ig.LHalfBindings = append(ig.LHalfBindings, hex())
		}
		w.PublicOutputs.ZDotRs = []string{hex()}

		n := slot + r.Intn(7) - 3
		if n < 0 {
			n = 0
		}
		for j := 0; j < n; j++ {
			w.PublicOutputs.LTensorFlat = append(w.PublicOutputs.LTensorFlat, hex())
		}
		var err error
		func() {
			defer func() {
				if p := recover(); p != nil {
					t.Fatalf("l_tensor_flat of %d entries for a slot of %d: panic %v", n, slot, p)
				}
			}()
			_, err = buildDAGAssignment(config, w)
		}()
		if (err == nil) != (n == slot) {
			t.Fatalf("l_tensor_flat of %d entries for a slot of %d: err = %v", n, slot, err)
		}
	}
}

// dagConfigFromWitness gives an atom a source layer only when the atom lies in
// some compute layer's atom range, and refuses it otherwise.
func TestPropertyDAGConfigFromWitnessNeedsASourceLayer(t *testing.T) {
	r := propertyRand(t)
	for i := 0; i < propertyCases; i++ {
		start := r.Intn(5)
		end := start + r.Intn(4)
		w := configWitness(t, fmt.Sprintf("[%d, %d]", start, end), `[0, 1]`, `[0]`)
		config, err := dagConfigFromWitness(w)
		inRange := 0 >= start && 0 < end
		if inRange {
			if err != nil {
				t.Fatalf("atom range [%d, %d): unexpected error %v", start, end, err)
			}
			if got := config.PointTemplateSources[0][0]; got != 0 {
				t.Fatalf("atom range [%d, %d): source %d, want 0", start, end, got)
			}
		} else if err == nil {
			t.Fatalf("atom range [%d, %d) does not hold atom 0, but it got source layer %d",
				start, end, config.PointTemplateSources[0][0])
		}
	}
}

// Negative counts and point lengths are errors, never a panic.
func TestPropertyDAGConfigFromWitnessRefusesNegativeSizes(t *testing.T) {
	r := propertyRand(t)
	for i := 0; i < propertyCases; i++ {
		w := configWitness(t, `[0, 1]`, `[0, 1]`, `[0]`)
		neg := -(r.Intn(1000) + 1)
		var what string
		switch r.Intn(4) {
		case 0:
			w.DAGLayers[0].NumClaims = neg
			what = "claim count"
		case 1:
			w.DAGCircuitDescription.PtOffsets = []int{-neg, 0}
			w.DAGCircuitDescription.PtData = make([]int, -neg)
			what = "point length"
		case 2:
			w.Config.NumInputGroups = neg
			what = "input group count"
		default:
			w.Config.NumPublicClaims = neg
			what = "public claim count"
		}
		var err error
		func() {
			defer func() {
				if p := recover(); p != nil {
					t.Fatalf("negative %s %d: panic %v", what, neg, p)
				}
			}()
			_, err = dagConfigFromWitness(w)
		}()
		if err == nil {
			t.Fatalf("negative %s %d was accepted", what, neg)
		}
	}
}
