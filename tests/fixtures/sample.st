PROGRAM MotorControl
VAR_INPUT
    Start_PB : BOOL;
    Stop_PB : BOOL;
END_VAR
VAR_OUTPUT
    Motor_Run : BOOL;
END_VAR
Motor_Run := (Start_PB OR Motor_Run) AND NOT Stop_PB;
END_PROGRAM
