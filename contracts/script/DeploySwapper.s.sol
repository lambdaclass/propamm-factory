// SPDX-License-Identifier: MIT
pragma solidity ^0.8.35;

import {Script, console} from "forge-std/Script.sol";
import {PropAMMSwapper} from "../test/mocks/PropAMMSwapper.sol";

/// Deploys the test-only PropAMMSwapper: `make deploy-swapper`. It holds nothing and has no owner
/// or constructor argument, so one deployment per chain serves every PropAMM; each swap names its
/// instance.
contract DeploySwapper is Script {
    function run() external {
        vm.startBroadcast();
        PropAMMSwapper swapper = new PropAMMSwapper();
        vm.stopBroadcast();
        console.log("PropAMMSwapper deployed at:", address(swapper));
    }
}
