// Adds one telemetry value with CayenneLPP's function for its type.
#pragma once
#include <CayenneLPP.h>

inline bool lpp_add(CayenneLPP& out, uint8_t channel, uint8_t type, const double v[3]) {
  switch (type) {
    case LPP_DIGITAL_INPUT: return out.addDigitalInput(channel, v[0]);
    case LPP_DIGITAL_OUTPUT: return out.addDigitalOutput(channel, v[0]);
    case LPP_ANALOG_INPUT: return out.addAnalogInput(channel, v[0]);
    case LPP_ANALOG_OUTPUT: return out.addAnalogOutput(channel, v[0]);
    case LPP_GENERIC_SENSOR: return out.addGenericSensor(channel, v[0]);
    case LPP_LUMINOSITY: return out.addLuminosity(channel, v[0]);
    case LPP_PRESENCE: return out.addPresence(channel, v[0]);
    case LPP_TEMPERATURE: return out.addTemperature(channel, v[0]);
    case LPP_RELATIVE_HUMIDITY: return out.addRelativeHumidity(channel, v[0]);
    case LPP_ACCELEROMETER: return out.addAccelerometer(channel, v[0], v[1], v[2]);
    case LPP_BAROMETRIC_PRESSURE: return out.addBarometricPressure(channel, v[0]);
    case LPP_VOLTAGE: return out.addVoltage(channel, v[0]);
    case LPP_CURRENT: return out.addCurrent(channel, v[0]);
    case LPP_FREQUENCY: return out.addFrequency(channel, v[0]);
    case LPP_PERCENTAGE: return out.addPercentage(channel, v[0]);
    case LPP_ALTITUDE: return out.addAltitude(channel, v[0]);
    case LPP_CONCENTRATION: return out.addConcentration(channel, v[0]);
    case LPP_POWER: return out.addPower(channel, v[0]);
    case LPP_DISTANCE: return out.addDistance(channel, v[0]);
    case LPP_ENERGY: return out.addEnergy(channel, v[0]);
    case LPP_DIRECTION: return out.addDirection(channel, v[0]);
    case LPP_UNIXTIME: return out.addUnixTime(channel, v[0]);
    case LPP_GYROMETER: return out.addGyrometer(channel, v[0], v[1], v[2]);
    case LPP_COLOUR: return out.addColour(channel, v[0], v[1], v[2]);
    case LPP_GPS: return out.addGPS(channel, v[0], v[1], v[2]);
    case LPP_SWITCH: return out.addSwitch(channel, v[0]);
    default: return false;
  }
}
